use crate::backend::{Backend, Device, RESTORE_ERROR, Registry};
use anisette::{
    protocol::{
        HeadersRequest, Identifier, InputError, MAX_MESSAGE_BYTES, ServerMessage, parse_message,
    },
    session::Session,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::ValueEnum;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::{
    Method, Request, Response as HttpResponse, StatusCode,
    body::{Bytes, Incoming},
    header::{self, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::Value;
use std::{convert::Infallible, future::ready, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        self, Message,
        protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
    },
};

const CLIENT_WAIT: Duration = Duration::from_secs(3);
const EXECUTION_WAIT: Duration = Duration::from_secs(35);
const V1_INIT_SLOTS: usize = 2;
const HEADER_SLOTS: usize = 4;
const SESSION_SLOTS: usize = 4;
const MAX_WS_CLIENT_MESSAGE: usize = 256 * 1024;
type Command = (Bytes, oneshot::Sender<(Value, bool)>);
type Response = HttpResponse<Full<Bytes>>;
type Reply = Result<Response, StatusCode>;

struct App {
    registry: Arc<Registry>,
    stopping: watch::Receiver<bool>,
    v1_init: Arc<Semaphore>,
    headers: Arc<Semaphore>,
    sessions: Arc<Semaphore>,
    requests: Arc<Semaphore>,
}

pub fn serve(
    registry: Arc<Registry>,
    listener: impl Future<Output = std::io::Result<TcpListener>>,
    shutdown: impl Future,
) -> anisette::provisioning::Result<()> {
    let result = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(V1_INIT_SLOTS + HEADER_SLOTS + SESSION_SLOTS)
        .enable_all()
        .build()?
        .block_on(async {
            let listener = listener.await?;
            let mode = if registry.v1_enabled() {
                ""
            } else {
                "mode=v3-only; "
            };
            eprintln!(
                "Listening on {}; {mode}default backend={}; override per request with ?backend=android|macos|windows",
                listener.local_addr()?,
                registry.default.name()
            );
            accept(listener, registry.clone(), shutdown).await;
            Ok(())
        });
    registry.shutdown()?;
    result
}

pub(crate) async fn accept(listener: TcpListener, registry: Arc<Registry>, shutdown: impl Future) {
    let (stop, stopping) = watch::channel(false);
    let app = Arc::new(App {
        registry,
        stopping,
        v1_init: Arc::new(Semaphore::new(V1_INIT_SLOTS)),
        headers: Arc::new(Semaphore::new(HEADER_SLOTS)),
        sessions: Arc::new(Semaphore::new(SESSION_SLOTS)),
        requests: Arc::new(Semaphore::new(32)),
    });
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .max_headers(64);
    let mut connections = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = connections.join_next() => continue,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, _)) = accepted else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        if connections.len() >= 64 {
            continue;
        }
        let app = app.clone();
        let mut stopping = app.stopping.clone();
        let service = service_fn(move |request| handle(app.clone(), request));
        let connection = http
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades();
        connections.spawn(async move {
            tokio::pin!(connection);
            tokio::select! {
                biased;
                _ = stopping.wait_for(|stop| *stop) => {}
                _ = &mut connection => return,
            }
            connection.as_mut().graceful_shutdown();
            // A peer that stops reading must not hold process shutdown open.
            let _ = timeout(Duration::from_secs(45), connection).await;
        });
    }
    let _ = stop.send(true);
    drop(listener);
    while connections.join_next().await.is_some() {}
    // Permits stay in workers until native execution and cleanup actually finish.
    let _v1_init = app.v1_init.acquire_many(V1_INIT_SLOTS as u32).await;
    let _headers = app.headers.acquire_many(HEADER_SLOTS as u32).await;
    let _sessions = app.sessions.acquire_many(SESSION_SLOTS as u32).await;
}

fn empty(status: StatusCode) -> Response {
    let mut response = Response::default();
    *response.status_mut() = status;
    response
}
fn json(value: Value) -> Response {
    HttpResponse::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::from(value.to_string()))
        .expect("static HTTP headers")
}
fn failure(message: &'static str) -> Response {
    json(serde_json::json!(ServerMessage::GetHeadersError {
        message
    }))
}
fn metadata(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        "implementation-version",
        HeaderValue::from_static(concat!("anisette-server-rs/", env!("CARGO_PKG_VERSION"))),
    );
}
async fn handle(app: Arc<App>, request: Request<Incoming>) -> Result<Response, Infallible> {
    let mut response = timeout(Duration::from_secs(40), route(app, request))
        .await
        .unwrap_or(Err(StatusCode::REQUEST_TIMEOUT))
        .unwrap_or_else(empty);
    metadata(&mut response);
    Ok(response)
}
fn select_backend(query: Option<&str>, default: Backend) -> Result<Backend, StatusCode> {
    match query {
        None | Some("") => Ok(default),
        Some(query) => query
            .strip_prefix("backend=")
            .and_then(|value| Backend::from_str(value, false).ok())
            .ok_or(StatusCode::BAD_REQUEST),
    }
}
async fn route(app: Arc<App>, request: Request<Incoming>) -> Reply {
    if *app.stopping.borrow() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let _permit = permit(&app.requests)?;
    let backend = || select_backend(request.uri().query(), app.registry.default);
    let allow = match (request.uri().path(), request.method()) {
        ("/", _) if !app.registry.v1_enabled() => return Err(StatusCode::NOT_FOUND),
        ("/", &Method::GET) => return v1(backend()?, app).await,
        ("/v3/client_info", &Method::GET | &Method::HEAD) => {
            let profile = app.registry.config.backend(backend()?).profile();
            return Ok(json(serde_json::json!(profile)));
        }
        ("/v3/get_headers", &Method::POST) => {
            return headers(backend()?, app, request.into_body()).await;
        }
        ("/v3/provisioning_session", &Method::GET) => return provision(backend()?, app, request),
        ("/" | "/v3/provisioning_session", _) => "GET",
        ("/v3/client_info", _) => "GET, HEAD",
        ("/v3/get_headers", _) => "POST",
        _ => return Err(StatusCode::NOT_FOUND),
    };
    let mut response = empty(StatusCode::METHOD_NOT_ALLOWED);
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(allow));
    Ok(response)
}

async fn within<T, E>(budget: Duration, work: impl Future<Output = Result<T, E>>) -> Option<T> {
    timeout(budget, work).await.ok()?.ok()
}
fn permit(slots: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, StatusCode> {
    slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
fn spawn_worker<T: Send + 'static>(
    permit: OwnedSemaphorePermit,
    work: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
}

async fn within_deadline<T, E>(
    deadline: Instant,
    work: impl Future<Output = Result<T, E>>,
) -> Option<T> {
    timeout_at(deadline, work).await.ok()?.ok()
}
async fn v1(backend: Backend, app: Arc<App>) -> Reply {
    let deadline = Instant::now() + EXECUTION_WAIT;
    let mut sender = app.registry.existing_v1_sender(backend);
    if sender.is_none() {
        let task = spawn_worker(permit(&app.v1_init)?, move || {
            app.registry.v1_sender(backend)
        });
        sender = within_deadline(deadline, task).await.and_then(Result::ok);
    }
    if let Some(sender) = sender {
        let (reply, receive) = oneshot::channel();
        sender
            .try_send(reply)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if let Some(value) = within_deadline(deadline, receive).await {
            return Ok(json(value));
        }
    }
    let mut response = failure("V1 worker unavailable");
    *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    Ok(response)
}
fn decode_headers(bytes: Bytes) -> Result<(Identifier, Vec<u8>), InputError> {
    let request = parse_message::<HeadersRequest>(&bytes)?;
    drop(bytes); // The parsed request already owns the Base64 data.
    request.decode()
}
async fn headers(backend: Backend, app: Arc<App>, body: Incoming) -> Reply {
    let body = Limited::new(body, MAX_MESSAGE_BYTES).collect();
    let bytes = match timeout(CLIENT_WAIT, body).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(e)) if e.is::<LengthLimitError>() => return Err(StatusCode::PAYLOAD_TOO_LARGE),
        Ok(Err(_)) => return Err(StatusCode::BAD_REQUEST),
        Err(_) => return Err(StatusCode::REQUEST_TIMEOUT),
    };
    let task = spawn_worker(permit(&app.headers)?, move || {
        let Ok((identifier, state)) = decode_headers(bytes) else {
            return Err("invalid identifier or state");
        };
        app.registry
            .v3_device(backend, identifier, Some(state))?
            .v3_headers()
            .map_err(|_| RESTORE_ERROR)
    });
    Ok(within(EXECUTION_WAIT, task)
        .await
        .unwrap_or(Err(RESTORE_ERROR))
        .map_or_else(failure, json))
}

fn upgrade_response<B>(request: &Request<B>) -> Result<Response, ()> {
    if request.headers().contains_key(header::ORIGIN) {
        return Err(());
    }
    let key = request.headers().get("sec-websocket-key").ok_or(())?;
    if STANDARD.decode_slice(key.as_bytes(), &mut [0; 16]) != Ok(16) {
        return Err(());
    }
    tungstenite::handshake::server::create_response_with_body(request, Full::default)
        .map_err(|_| ())
}
fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_CLIENT_MESSAGE))
        .max_frame_size(Some(MAX_WS_CLIENT_MESSAGE))
        .max_write_buffer_size(MAX_MESSAGE_BYTES + 65536)
}
fn provision(backend: Backend, app: Arc<App>, mut request: Request<Incoming>) -> Reply {
    let response = upgrade_response(&request).map_err(|_| StatusCode::BAD_REQUEST)?;
    let permit = permit(&app.sessions)?;
    let stopping = app.stopping.clone();
    tokio::spawn(async move {
        let Some(upgraded) = within(CLIENT_WAIT, hyper::upgrade::on(&mut request)).await else {
            return;
        };
        let socket = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Server,
            Some(websocket_config()),
        )
        .await;
        let (sender, mut receiver) = mpsc::channel::<Command>(1);
        let task = spawn_worker(permit, move || {
            let open = |id| app.registry.v3_device(backend, id, None);
            let mut session = Session::<Device>::new();
            while let Some((bytes, reply)) = receiver.blocking_recv()
                && !reply.is_closed()
            {
                let Some(value) = session.receive(&bytes, open) else {
                    break;
                };
                let closed = session.is_closed();
                if reply.send((value, closed)).is_err() || closed {
                    break;
                }
            }
        });
        conversation(socket, sender, stopping).await;
        let _ = task.await;
    });
    Ok(response)
}

async fn conversation<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
    sender: mpsc::Sender<Command>,
    mut stopping: watch::Receiver<bool>,
) {
    let send = async |socket: &mut WebSocketStream<S>, value: Value| {
        let message = Message::text(value.to_string());
        within(CLIENT_WAIT, socket.send(message)).await.is_some()
    };
    if *stopping.borrow() || !send(&mut socket, Session::<Device>::initial_message()).await {
        return;
    }
    let timed_out = || (serde_json::json!(ServerMessage::Timeout), true);
    loop {
        let exchange = async {
            let mut frames = socket
                .by_ref()
                .take(16)
                .skip_while(|item| ready(matches!(item, Ok(Message::Ping(_) | Message::Pong(_)))));
            let frame = match timeout(CLIENT_WAIT, frames.next()).await {
                Ok(Some(Ok(m @ (Message::Text(_) | Message::Binary(_))))) => m,
                Err(_) => return Some(timed_out()),
                _ => return None,
            };
            let (reply, receive) = oneshot::channel();
            sender.try_send((frame.into_data(), reply)).ok()?;
            match timeout(EXECUTION_WAIT, receive).await {
                Ok(Ok(reply)) => Some(reply),
                Ok(Err(_)) => None,
                Err(_) => Some(timed_out()),
            }
        };
        let response = tokio::select! {
            _ = stopping.changed() => break,
            reply = exchange => reply,
        };
        let Some((value, closed)) = response else {
            break;
        };
        if !send(&mut socket, value).await || closed {
            break;
        }
    }
    let close = CloseFrame {
        code: CloseCode::Normal,
        reason: "".into(),
    };
    let _ = timeout(CLIENT_WAIT, socket.close(Some(close))).await;
    drop(sender);
}

#[cfg(test)]
mod tests {
    use super::{
        Arc, Backend, Bytes, Command, Duration, HeaderValue, InputError, MAX_MESSAGE_BYTES,
        Request, Semaphore, StatusCode, StreamExt, TcpListener, Value, conversation,
        decode_headers, header, json, metadata, mpsc, select_backend, spawn_worker,
        upgrade_response, watch, websocket_config,
    };
    use futures_util::SinkExt;
    use tokio::{net::TcpStream, time};
    use tokio_tungstenite::{
        WebSocketStream, accept_async_with_config, client_async, tungstenite::Message,
    };
    #[tokio::test]
    async fn timed_out_request_keeps_capacity_until_worker_exits() {
        let slots = Arc::new(Semaphore::new(1));
        let permit = slots.clone().acquire_owned().await.unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let task = spawn_worker(permit, move || {
            wait.recv().unwrap();
        });
        assert!(time::timeout(Duration::ZERO, task).await.is_err());
        assert!(slots.clone().try_acquire_owned().is_err());
        release.send(()).unwrap();
        let _recovered = tokio::time::timeout(Duration::from_secs(2), slots.acquire())
            .await
            .unwrap()
            .unwrap();
    }
    type Client = WebSocketStream<TcpStream>;

    struct Worker {
        commands: mpsc::Receiver<Command>,
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    async fn connect() -> (Client, Worker) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, (server, _)) =
            tokio::try_join!(TcpStream::connect(addr), listener.accept()).unwrap();
        let ((client, _), server) = tokio::try_join!(
            client_async(format!("ws://{addr}/ws"), client),
            accept_async_with_config(server, Some(websocket_config())),
        )
        .unwrap();
        let (stop, stopping) = watch::channel(false);
        let (sender, commands) = mpsc::channel(1);
        let task = tokio::spawn(conversation(server, sender, stopping));
        (
            client,
            Worker {
                commands,
                stop,
                task,
            },
        )
    }

    async fn message(client: &mut Client) -> Message {
        time::timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn expect(client: &mut Client, result: &str) {
        let reply = message(client).await;
        let value: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
        assert_eq!(value["result"], result);
    }

    impl Worker {
        async fn step(&mut self, client: &mut Client, input: Message, result: &str, closed: bool) {
            client.send(input).await.unwrap();
            let (bytes, reply) = self.commands.recv().await.unwrap();
            assert_eq!(bytes, "{}");
            reply
                .send((serde_json::json!({"result": result}), closed))
                .unwrap();
            expect(client, result).await;
        }
        async fn released(mut self) {
            time::timeout(Duration::from_secs(5), self.task)
                .await
                .unwrap()
                .unwrap();
            assert!(self.commands.recv().await.is_none());
        }
    }

    #[tokio::test]
    async fn websocket_transport_with_stub_worker_closes_and_releases_channels() {
        let (mut client, mut worker) = connect().await;
        expect(&mut client, "GiveIdentifier").await;
        let text = Message::text("{}");
        worker
            .step(
                &mut client,
                text.clone(),
                "GiveStartProvisioningData",
                false,
            )
            .await;
        worker
            .step(
                &mut client,
                Message::binary(b"{}".as_slice()),
                "GiveEndProvisioningData",
                false,
            )
            .await;
        worker
            .step(&mut client, text, "ProvisioningSuccess", true)
            .await;
        assert!(matches!(message(&mut client).await, Message::Close(_)));
        worker.released().await;

        let (mut client, worker) = connect().await;
        expect(&mut client, "GiveIdentifier").await;
        time::pause();
        time::advance(super::CLIENT_WAIT).await;
        time::resume();
        expect(&mut client, "Timeout").await;
        worker.released().await;

        let (client, worker) = connect().await;
        drop(client);
        worker.released().await;

        let (mut client, worker) = connect().await;
        expect(&mut client, "GiveIdentifier").await;
        worker.stop.send(true).unwrap();
        assert!(matches!(message(&mut client).await, Message::Close(_)));
        worker.released().await;
    }
    #[tokio::test]
    async fn websocket_shutdown_cancels_a_pending_command() {
        let (mut client, mut worker) = connect().await;
        expect(&mut client, "GiveIdentifier").await;
        client.send(Message::text("{}")).await.unwrap();
        let (_, reply) = worker.commands.recv().await.unwrap();
        worker.stop.send(true).unwrap();
        assert!(matches!(message(&mut client).await, Message::Close(_)));
        assert!(reply.is_closed());
        worker.released().await;
    }
    #[test]
    fn metadata_disables_caching_and_identifies_implementation() {
        let mut response = json(serde_json::json!({}));
        metadata(&mut response);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert!(
            response.headers()["implementation-version"]
                .to_str()
                .unwrap()
                .starts_with("anisette-server-rs/")
        );
    }
    #[test]
    fn websocket_handshake_validates_key_origin_and_protocol() {
        let mut request = Request::builder()
            .method("GET")
            .uri("/v3/provisioning_session")
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(())
            .unwrap();
        let response = upgrade_response(&request).unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(
            response.headers()["sec-websocket-accept"],
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        request.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(upgrade_response(&request).is_err());
        request.headers_mut().remove(header::ORIGIN);
        let mut reject_key = |value| {
            request
                .headers_mut()
                .insert("sec-websocket-key", HeaderValue::from_static(value));
            assert!(upgrade_response(&request).is_err());
        };
        reject_key("bad");
        reject_key("dGhlIHNhbXBsZSBub25j");
        reject_key("dGhlIHNhbXBsZSBub25jZSE=");
        request.headers_mut().insert(
            "sec-websocket-key",
            HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
        );
        request.headers_mut().remove("upgrade");
        assert!(upgrade_response(&request).is_err());
    }
    #[test]
    fn body_errors_are_rejected_before_backend_execution() {
        assert_eq!(
            decode_headers(Bytes::from("{}")),
            Err(InputError::InvalidJson)
        );
        let invalid = Bytes::from(r#"{"identifier":"AA==","adi_pb":"AA=="}"#);
        assert_eq!(decode_headers(invalid), Err(InputError::InvalidIdentifier));
        let oversized = Bytes::from(vec![0; MAX_MESSAGE_BYTES + 1]);
        assert_eq!(decode_headers(oversized), Err(InputError::TooLarge));
    }
    #[test]
    fn query_parameter_selects_backend_or_rejects_invalid_values() {
        assert_eq!(select_backend(None, Backend::Android), Ok(Backend::Android));
        assert_eq!(select_backend(Some(""), Backend::Macos), Ok(Backend::Macos));
        let select = |query| select_backend(Some(query), Backend::Android);
        assert_eq!(select("backend=android"), Ok(Backend::Android));
        assert_eq!(select("backend=macos"), Ok(Backend::Macos));
        assert_eq!(select("backend=windows"), Ok(Backend::Windows));
        let invalid = Err(StatusCode::BAD_REQUEST);
        assert_eq!(select("backend=ios"), invalid);
        assert_eq!(select("backend="), invalid);
        assert_eq!(select("other=android"), invalid);
        assert_eq!(select("backend=android&backend=macos"), invalid);
        assert_eq!(select("backend=android&extra=1"), invalid);
    }
    #[tokio::test(start_paused = true)]
    async fn http_routes_enforce_methods_payload_limits_and_body_timeouts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = tempfile::tempdir().unwrap();
        let config = crate::config::RuntimeConfig::from_pairs([]).unwrap();
        let registry = Arc::new(super::Registry::new(Backend::Android, root.path(), config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, shutdown) = super::oneshot::channel::<()>();
        let server = tokio::spawn(super::accept(listener, registry, async {
            let _ = shutdown.await;
        }));

        let exchange = async |raw: &[u8]| -> String {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let _ = stream.write_all(raw).await;
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
            String::from_utf8(buf).unwrap()
        };

        let not_found =
            exchange(b"GET /missing HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await;
        assert!(not_found.starts_with("HTTP/1.1 404 "));

        let bad_method = exchange(
            b"DELETE /v3/client_info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(bad_method.starts_with("HTTP/1.1 405 "));
        assert!(bad_method.contains("allow: GET, HEAD\r\n"));

        let bad_headers = exchange(
            b"POST /v3/get_headers HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await;
        assert!(bad_headers.starts_with("HTTP/1.1 200 "));
        assert!(bad_headers.contains(r#""result":"GetHeadersError""#));
        assert!(bad_headers.contains(r#""message":"invalid identifier or state""#));

        let too_large_len = MAX_MESSAGE_BYTES + 1;
        let mut too_large_req = format!(
            "POST /v3/get_headers HTTP/1.1\r\nHost: localhost\r\nContent-Length: {too_large_len}\r\nConnection: close\r\n\r\n"
        )
        .into_bytes();
        too_large_req.resize(too_large_req.len() + too_large_len, b' ');
        let too_large = exchange(&too_large_req).await;
        assert!(too_large.starts_with("HTTP/1.1 413 "));

        // Stalled request body triggers 408 Request Timeout deterministically under paused time.
        let mut stalled = TcpStream::connect(addr).await.unwrap();
        stalled
            .write_all(
                b"POST /v3/get_headers HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{",
            )
            .await
            .unwrap();
        let mut timed_out = Vec::new();
        stalled.read_to_end(&mut timed_out).await.unwrap();
        assert!(
            String::from_utf8(timed_out)
                .unwrap()
                .starts_with("HTTP/1.1 408 ")
        );

        let _ = stop.send(());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn v3_only_disables_root_and_serves_v3_endpoints() {
        let config = crate::config::RuntimeConfig::from_pairs([]).unwrap();
        let registry = Arc::new(super::Registry::new_v3_only(Backend::Android, config));
        assert!(!registry.v1_enabled());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, shutdown) = super::oneshot::channel::<()>();
        let server = tokio::spawn(super::accept(listener, registry.clone(), async {
            let _ = shutdown.await;
        }));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let root_get = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(root_get.status(), StatusCode::NOT_FOUND);

        let root_post = client.post(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(root_post.status(), StatusCode::NOT_FOUND);

        let root_head = client.head(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(root_head.status(), StatusCode::NOT_FOUND);

        let info = client
            .get(format!("http://{addr}/v3/client_info"))
            .send()
            .await
            .unwrap();
        assert_eq!(info.status(), StatusCode::OK);
        let profile: Value = info.json().await.unwrap();
        assert_eq!(profile["client_info"], adi_android::CLIENT_INFO);
        assert_eq!(profile["user_agent"], adi_android::USER_AGENT);

        let headers = client
            .post(format!("http://{addr}/v3/get_headers"))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(headers.status(), StatusCode::OK);
        let body: Value = headers.json().await.unwrap();
        assert_eq!(body["result"], "GetHeadersError");
        assert_eq!(body["message"], "invalid identifier or state");

        let _ = stop.send(());
        server.await.unwrap();
        assert!(registry.shutdown().is_ok());
    }
}
