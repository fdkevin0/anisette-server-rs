//! Explicit device-only integration test; uses temporary identities and never prints secrets.
use super::{Arc, backend, config::RuntimeConfig, http, store};
use anisette::{
    protocol::ClientInfo,
    provisioning::{Exchange, FinishData},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{
    net::{SocketAddr, TcpListener, TcpStream},
    thread,
    time::Duration,
};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::{self, Message};

struct Server {
    addr: SocketAddr,
    client: Client,
    stop: watch::Sender<bool>,
    task: Option<thread::JoinHandle<()>>,
}
impl Server {
    fn start(binary: Arc<backend::Assets>, path: &std::path::Path, config: RuntimeConfig) -> Self {
        let registry = backend::Registry::start(binary, path, config).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, mut stopping) = watch::channel(false);
        let task = thread::spawn(move || {
            let listener = async { tokio::net::TcpListener::from_std(listener) };
            http::serve(registry, listener, stopping.changed()).unwrap();
        });
        Self {
            addr,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(40))
                .build()
                .unwrap(),
            stop,
            task: Some(task),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn get(&self, path: &str) -> Value {
        let response = self.client.get(self.url(path)).send().unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        response.json().unwrap()
    }

    fn headers(&self, request: &Value, routing: &str) -> Value {
        let value: Value = self
            .client
            .post(self.url("/v3/get_headers"))
            .json(request)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(value["result"], "Headers");
        assert!(
            value["X-Apple-I-MD-RINFO"] == routing,
            "unexpected V3 routing"
        );
        assert!(!value["X-Apple-I-MD"].as_str().unwrap().is_empty());
        assert!(!value["X-Apple-I-MD-M"].as_str().unwrap().is_empty());
        value
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.task.take().unwrap().join().unwrap();
    }
}
fn socket(server: &Server) -> tungstenite::WebSocket<TcpStream> {
    let stream = TcpStream::connect(server.addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(40)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (mut socket, _) = tungstenite::client(
        format!("ws://{}/v3/provisioning_session", server.addr),
        stream,
    )
    .unwrap();
    assert_eq!(read(&mut socket)["result"], "GiveIdentifier");
    socket
}
fn read(socket: &mut tungstenite::WebSocket<TcpStream>) -> Value {
    serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap()
}
fn send(socket: &mut tungstenite::WebSocket<TcpStream>, value: Value) {
    socket
        .send(Message::Text(value.to_string().into()))
        .unwrap();
}

fn load(backend: backend::Backend, variable: &str) -> Arc<backend::Assets> {
    let path = std::env::var_os(variable).unwrap_or_else(|| panic!("set {variable} explicitly"));
    Arc::new(backend.load(std::path::Path::new(&path)).unwrap())
}

pub(super) fn android_assets() -> Arc<backend::Assets> {
    load(backend::Backend::Android, "ANISETTE_ANDROID_LIBS")
}

pub(super) fn macos_assets() -> Arc<backend::Assets> {
    load(backend::Backend::Macos, "ANISETTE_MACOS_BINARY")
}

pub(super) fn windows_assets() -> Arc<backend::Assets> {
    load(backend::Backend::Windows, "ANISETTE_WINDOWS_BINARY")
}

#[test]
#[ignore = "requires ANISETTE_MACOS_BINARY, Apple network access and permitted Unicorn JIT"]
fn live_macos_http_restart_and_standard_v3() {
    run_live(&macos_assets(), "50660608");
}

#[test]
#[ignore = "requires ANISETTE_MACOS_BINARY, Apple network access and permitted Unicorn JIT"]
fn live_macos_v3_override_and_extended_provisioning() {
    let binary = macos_assets();
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("device");
    let config = RuntimeConfig::from_pairs([("ANISETTE_MACOS_V3_ROUTING", "17")]).unwrap();
    let server = Server::start(binary.clone(), &directory, config);
    let (standard, _) = provision_v3(&server, standard_v3_end);
    server.headers(&standard, "17");
    let (extended, routing) = provision_v3(&server, |finish| {
        let mut end = standard_v3_end(finish);
        end["X-Apple-I-MD-RINFO"] = json!(finish.routing.to_string());
        end
    });
    let routing = routing.to_string();
    server.headers(&extended, &routing);
    drop(server);
    let server = Server::start(binary, &directory, RuntimeConfig::from_pairs([]).unwrap());
    server.headers(&standard, "17");
    server.headers(&extended, &routing);
}

fn standard_v3_end(finish: &FinishData) -> Value {
    json!({"ptm": STANDARD.encode(&finish.ptm), "tk": STANDARD.encode(&finish.tk)})
}

#[test]
#[ignore = "requires ANISETTE_ANDROID_LIBS, Apple network and permitted Unicorn JIT"]
fn live_android_http_restart_and_standard_v3() {
    run_live(&android_assets(), "17106176");
}

#[test]
#[ignore = "requires ANISETTE_WINDOWS_BINARY, Apple network and permitted Unicorn JIT"]
fn live_windows_http_restart_and_standard_v3() {
    run_live(&windows_assets(), "84215040");
}

fn run_live(binary: &Arc<backend::Assets>, expected_routing: &str) {
    let compiled_profile = binary.backend().compiled_profile();
    let defaults = || RuntimeConfig::from_pairs([]).unwrap();
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("device");
    let server = Server::start(binary.clone(), &directory, defaults());
    let profile = server.get("/v3/client_info");
    assert_eq!(profile["client_info"], compiled_profile.client_info);
    assert_eq!(profile["user_agent"], compiled_profile.user_agent);
    let first = server.get("/");
    assert!(!first["X-Apple-I-MD"].as_str().unwrap().is_empty());
    assert!(!first["X-Apple-I-MD-M"].as_str().unwrap().is_empty());
    assert!(!first["X-Mme-Device-Id"].as_str().unwrap().is_empty());
    let next = server.get("/");
    assert!(first["X-Apple-I-MD-M"] == next["X-Apple-I-MD-M"]);
    assert!(first["X-Mme-Device-Id"] == next["X-Mme-Device-Id"]);
    drop(server);
    let identity_path = directory
        .join(binary.backend().name())
        .join("identity.json");
    let mut legacy: Value =
        serde_json::from_slice(&std::fs::read(&identity_path).unwrap()).unwrap();
    // A failed startup must leave the record intact and release its lock before retry.
    std::fs::write(&identity_path, b"{}").unwrap();
    let error = backend::Registry::start(binary.clone(), &directory, defaults())
        .err()
        .expect("invalid state must fail startup");
    assert_eq!(error.to_string(), "invalid state record");
    assert!(std::fs::read(&identity_path).unwrap() == b"{}");

    legacy["headers"]["client_info"] = json!("<Legacy>");
    legacy["headers"]["user_agent"] = json!("legacy/1.0");
    std::fs::write(&identity_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let server = Server::start(binary.clone(), &directory, defaults());
    let restored = server.get("/");
    assert!(first["X-Apple-I-MD-M"] == restored["X-Apple-I-MD-M"]);
    assert!(first["X-Mme-Device-Id"] == restored["X-Mme-Device-Id"]);
    assert_eq!(restored["X-MMe-Client-Info"], compiled_profile.client_info);
    assert_eq!(restored["User-Agent"], compiled_profile.user_agent);

    let record: Value = serde_json::from_slice(&std::fs::read(&identity_path).unwrap()).unwrap();
    assert_eq!(
        record["headers"]["client_info"],
        compiled_profile.client_info
    );
    assert_eq!(record["headers"]["user_agent"], compiled_profile.user_agent);
    let identifier: [u8; 16] = serde_json::from_value(record["identifier"].clone()).unwrap();
    let request = json!({"identifier":STANDARD.encode(identifier),"adi_pb":record["adi_pb"]});
    let check_restore = || {
        let routing = first["X-Apple-I-MD-RINFO"].as_str().unwrap();
        let response = server.headers(&request, routing);
        assert!(response["X-Apple-I-MD-M"] == first["X-Apple-I-MD-M"]);
    };
    check_restore();
    check_restore();
    let bad = server
        .client
        .post(server.url("/v3/get_headers"))
        .body("{}")
        .send()
        .unwrap();
    assert_eq!(bad.status(), 200);
    assert_eq!(bad.json::<Value>().unwrap()["result"], "GetHeadersError");
    let large = server
        .client
        .post(server.url("/v3/get_headers"))
        .body(vec![b' '; anisette::protocol::MAX_MESSAGE_BYTES + 1])
        .send()
        .unwrap();
    assert_eq!(large.status(), 413);

    let first_ws = socket(&server);
    let second_ws = socket(&server);
    let third_ws = socket(&server);
    let fourth_ws = socket(&server);
    let excess = tungstenite::connect(format!("ws://{}/v3/provisioning_session", server.addr));
    assert!(matches!(excess, Err(tungstenite::Error::Http(response)) if response.status() == 503));
    let close = |mut ws| {
        send(&mut ws, json!({}));
        assert_eq!(read(&mut ws)["result"], "InvalidIdentifier");
    };
    close(first_ws);
    close(second_ws);
    close(third_ws);
    close(fourth_ws);

    let (device, _) = provision_v3(&server, standard_v3_end);
    let provisioned = server.headers(&device, expected_routing);
    assert!(provisioned["X-Apple-I-MD-M"] != first["X-Apple-I-MD-M"]);
    check_restore();
    let repeated = server.headers(&device, expected_routing);
    assert!(repeated["X-Apple-I-MD-M"] == provisioned["X-Apple-I-MD-M"]);
    drop(server);

    let config = RuntimeConfig::from_pairs([
        ("ANISETTE_ANDROID_V3_ROUTING", "1"),
        ("ANISETTE_MACOS_V3_ROUTING", "1"),
        ("ANISETTE_WINDOWS_V3_ROUTING", "1"),
        ("ANISETTE_ANDROID_USER_AGENT", "Restart/1"),
        ("ANISETTE_MACOS_USER_AGENT", "Restart/1"),
        ("ANISETTE_WINDOWS_USER_AGENT", "Restart/1"),
        ("ANISETTE_SERIAL_NUMBER", "new serial"),
    ])
    .unwrap();
    let server = Server::start(binary.clone(), &directory, config);
    let v1 = server.get("/");
    assert_eq!(v1["User-Agent"], "Restart/1");
    assert_eq!(v1["X-Apple-I-SRL-NO"], "new serial");
    assert!(
        v1["X-Mme-Device-Id"] == first["X-Mme-Device-Id"],
        "device ID changed"
    );
    assert!(
        v1["X-Apple-I-MD-M"] == first["X-Apple-I-MD-M"],
        "machine ID changed"
    );
    let restarted = server.headers(&device, expected_routing);
    assert!(restarted["X-Apple-I-MD-M"] == provisioned["X-Apple-I-MD-M"]);
    // A failed commit must withhold the OTP and retire the worker even after storage returns.
    let moved = root.path().join("moved");
    let get = || server.client.get(server.url("/")).send().unwrap();
    std::fs::rename(&directory, &moved).unwrap();
    let failed = get();
    assert_eq!(failed.status(), 503);
    assert!(
        failed.json::<Value>().unwrap()
            == json!({"result": "GetHeadersError", "message": "V1 worker unavailable"})
    );
    std::fs::rename(moved, &directory).unwrap();
    assert_eq!(get().status(), 503);
    drop(server);
    let store = store::Store::open_backend(&directory, binary.backend().name()).unwrap();
    let (_, _, saved) = store.load().unwrap().unwrap();
    assert_eq!(saved.serial, "new serial");
}

fn provision_v3(server: &Server, build_end: impl FnOnce(&FinishData) -> Value) -> (Value, u64) {
    let mut id = [0; 16];
    getrandom::fill(&mut id).unwrap();
    let profile = server.get("/v3/client_info");
    let (exchange, spim) = Exchange::start(
        id,
        ClientInfo {
            client_info: profile["client_info"].as_str().unwrap(),
            user_agent: profile["user_agent"].as_str().unwrap(),
        },
    )
    .unwrap();
    let mut ws = socket(server);
    send(&mut ws, json!({"identifier":STANDARD.encode(id)}));
    assert_eq!(read(&mut ws)["result"], "GiveStartProvisioningData");
    send(&mut ws, json!({"spim":STANDARD.encode(spim)}));
    let start = read(&mut ws);
    assert_eq!(start["result"], "GiveEndProvisioningData");
    let finish = exchange
        .finish(&STANDARD.decode(start["cpim"].as_str().unwrap()).unwrap())
        .unwrap();
    send(&mut ws, build_end(&finish));
    let end = read(&mut ws);
    assert_eq!(end["result"], "ProvisioningSuccess");
    let request = json!({"identifier":STANDARD.encode(id),"adi_pb":end["adi_pb"]});
    (request, finish.routing)
}
