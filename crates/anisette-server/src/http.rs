use crate::backend::{Backend, Device, Registry};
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
    time::timeout,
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
        .max_blocking_threads(8)
        .enable_all()
        .build()?
        .block_on(async {
            let listener = listener.await?;
            eprintln!(
                "Listening on {}; default backend={}; override per request with ?backend=android|macos|windows",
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
        v1_init: Arc::new(Semaphore::new(2)),
        headers: Arc::new(Semaphore::new(4)),
        sessions: Arc::new(Semaphore::new(4)),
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
            if !*stopping.borrow() {
                tokio::select! {
                    _ = &mut connection => return,
                    _ = stopping.changed() => {}
                }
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
    let _v1_init = app.v1_init.acquire_many(2).await;
    let _headers = app.headers.acquire_many(4).await;
    let _sessions = app.sessions.acquire_many(4).await;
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
fn select_backend(query: Option<&str>, default: Backend) -> Result<Backend, ()> {
    match query {
        None | Some("") => Ok(default),
        Some(query) => {
            Backend::from_str(query.strip_prefix("backend=").ok_or(())?, false).map_err(|_| ())
        }
    }
}
async fn route(app: Arc<App>, request: Request<Incoming>) -> Reply {
    if *app.stopping.borrow() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let _permit = permit(&app.requests)?;
    let backend = || {
        select_backend(request.uri().query(), app.registry.default)
            .map_err(|_| StatusCode::BAD_REQUEST)
    };
    let allow = match (request.uri().path(), request.method()) {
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

async fn v1(backend: Backend, app: Arc<App>) -> Reply {
    let mut sender = app.registry.existing_v1_sender(backend);
    if sender.is_none() {
        let task = spawn_worker(permit(&app.v1_init)?, move || {
            app.registry.v1_sender(backend)
        });
        sender = within(EXECUTION_WAIT, task).await.and_then(Result::ok);
    }
    if let Some(sender) = sender {
        let (reply, receive) = oneshot::channel();
        sender
            .try_send(reply)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if let Some(value) = within(EXECUTION_WAIT, receive).await {
            return Ok(json(value));
        }
    }
    let mut response = failure("V1 worker unavailable");
    *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    Ok(response)
}
fn decode_headers(bytes: &[u8]) -> Result<(Identifier, Vec<u8>), InputError> {
    parse_message::<HeadersRequest>(bytes)?.decode()
}
async fn headers(backend: Backend, app: Arc<App>, body: Incoming) -> Reply {
    let body = Limited::new(body, MAX_MESSAGE_BYTES).collect();
    let bytes = match timeout(CLIENT_WAIT, body).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(e)) if e.is::<LengthLimitError>() => return Err(StatusCode::PAYLOAD_TOO_LARGE),
        Ok(Err(_)) => return Err(StatusCode::BAD_REQUEST),
        Err(_) => return Err(StatusCode::REQUEST_TIMEOUT),
    };
    let Ok((identifier, state)) = decode_headers(&bytes) else {
        return Ok(failure("invalid identifier or state"));
    };
    const RESTORE_ERROR: &str = "state restoration or OTP generation failed";
    let task = spawn_worker(permit(&app.headers)?, move || {
        let restore = app.registry.v3_device_factory(backend, Some(&state))?;
        restore(identifier)
            .and_then(Device::v3_headers)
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
    if STANDARD.decode(key.as_bytes()).map_err(|_| ())?.len() != 16 {
        return Err(());
    }
    tungstenite::handshake::server::create_response_with_body(request, Full::default)
        .map_err(|_| ())
}
fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES))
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
            let open = app.registry.v3_device_factory(backend, None);
            let mut session = Session::<Device>::new();
            while let Some((bytes, reply)) = receiver.blocking_recv()
                && !reply.is_closed()
            {
                let Some(value) = session.receive(&bytes, |id| open?(id)) else {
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
            let reply = within(EXECUTION_WAIT, receive).await;
            Some(reply.unwrap_or_else(timed_out))
        };
        let (value, closed) = tokio::select! {
            _ = stopping.changed() => break,
            reply = exchange => match reply {
                Some(reply) => reply,
                None => break,
            },
        };
        if !send(&mut socket, value).await || closed {
            break;
        }
    }
    drop(sender);
    let close = CloseFrame {
        code: CloseCode::Normal,
        reason: "".into(),
    };
    let _ = timeout(CLIENT_WAIT, socket.close(Some(close))).await;
}

#[cfg(test)]
mod tests {
    use super::{
        Arc, Backend, Command, Duration, HeaderValue, MAX_MESSAGE_BYTES, Request, Semaphore,
        StatusCode, StreamExt, TcpListener, Value, conversation, decode_headers, header, json,
        metadata, mpsc, select_backend, spawn_worker, upgrade_response, watch, websocket_config,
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
        request
            .headers_mut()
            .insert("sec-websocket-key", HeaderValue::from_static("bad"));
        assert!(upgrade_response(&request).is_err());
        request.headers_mut().insert(
            "sec-websocket-key",
            HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
        );
        request.headers_mut().remove("upgrade");
        assert!(upgrade_response(&request).is_err());
    }
    #[test]
    fn body_errors_are_rejected_before_backend_execution() {
        for bytes in [
            b"{}".as_slice(),
            b"{\"identifier\":\"AA==\",\"adi_pb\":\"AA==\"}",
            &vec![0; MAX_MESSAGE_BYTES + 1],
        ] {
            assert!(decode_headers(bytes).is_err());
        }
    }
    #[test]
    fn query_parameter_selects_backend_or_rejects_invalid_values() {
        assert_eq!(select_backend(None, Backend::Android), Ok(Backend::Android));
        assert_eq!(select_backend(Some(""), Backend::Macos), Ok(Backend::Macos));
        for (query, expected) in [
            ("backend=android", Backend::Android),
            ("backend=macos", Backend::Macos),
            ("backend=windows", Backend::Windows),
        ] {
            assert_eq!(select_backend(Some(query), Backend::Android), Ok(expected));
        }
        for invalid in [
            "backend=ios",
            "backend=",
            "other=android",
            "backend=android&backend=macos",
            "backend=android&extra=1",
        ] {
            assert!(select_backend(Some(invalid), Backend::Android).is_err());
        }
    }
}
