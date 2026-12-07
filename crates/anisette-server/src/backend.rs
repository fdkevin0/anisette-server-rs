use crate::{
    config::RuntimeConfig,
    store::{HeaderIdentity, Store},
};
use anisette::provisioning;
use anisette::{
    protocol::{ClientInfo, DSID, Identifier, ServerMessage, V1Headers},
    session::ProvisioningContext,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::ValueEnum;
use serde_json::Value;
use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
};
use tokio::sync::oneshot;

/// Verified static V3 routing fallbacks (`17106176` / `0x0105_0500` and `84215040` / `0x0505_0500`).
/// Apple's live `midFinishProvisioning` varies across shards (e.g. `50660608`, `84215040`), which
/// standard V3 clients omit when forwarding only `ptm` and `tk`.
const ANDROID_V3_ROUTING: u64 = 17_106_176;
const WINDOWS_V3_ROUTING: u64 = 84_215_040;
const MACOS_V3_ROUTING: u64 = 50_660_608;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Backend {
    Android,
    Macos,
    Windows,
}

impl Backend {
    const fn index(self) -> usize {
        match self {
            Self::Android => 0,
            Self::Macos => 1,
            Self::Windows => 2,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Android => "android",
            Self::Macos => "macos",
            Self::Windows => "windows",
        }
    }

    /// Last resort when neither the client, ADI nor configuration supplies routing.
    /// The macOS value is experimental but validated.
    pub const fn compiled_v3_fallback(self) -> Option<NonZeroU64> {
        NonZeroU64::new(match self {
            Self::Android => ANDROID_V3_ROUTING,
            Self::Windows => WINDOWS_V3_ROUTING,
            Self::Macos => MACOS_V3_ROUTING,
        })
    }

    pub fn default_binary_path(self) -> &'static Path {
        Path::new(match self {
            Self::Android => "/assets",
            Self::Macos => "/assets/CoreADI-26.x86_64",
            Self::Windows => "/assets/CoreADI.dll",
        })
    }

    pub const fn compiled_profile(self) -> ClientInfo<'static> {
        match self {
            Self::Macos => ClientInfo {
                client_info: adi_macos::provisioning::CLIENT_INFO,
                user_agent: adi_macos::provisioning::USER_AGENT,
            },
            // Android uses the Windows akd HTTP profile; its ADI binary remains Android.
            Self::Android => ClientInfo {
                client_info: adi_android::CLIENT_INFO,
                user_agent: adi_android::USER_AGENT,
            },
            // Windows CoreADI comes from iTunes; GSA rejects `com.apple.akd` with HTML 403
            // for this anisette, and Windows CFNetwork omits the `Darwin/...` suffix.
            Self::Windows => ClientInfo {
                client_info: adi_windows::CLIENT_INFO,
                user_agent: adi_windows::USER_AGENT,
            },
        }
    }

    pub fn load(self, path: &Path) -> Result<Assets, Box<dyn std::error::Error + Send + Sync>> {
        Ok(match self {
            Self::Macos => Assets::Macos(adi_macos::Binary::open(path)?),
            Self::Android => Assets::Android(adi_android::Libraries::open(path)?),
            Self::Windows => Assets::Windows(adi_windows::Binary::open(path)?),
        })
    }
}

impl std::str::FromStr for Backend {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "android" => Ok(Self::Android),
            "macos" => Ok(Self::Macos),
            "windows" => Ok(Self::Windows),
            _ => Err("unknown backend"),
        }
    }
}

#[derive(Debug)]
pub struct Registry {
    default: Backend,
    pub config: Arc<RuntimeConfig>,
    state_dir: PathBuf,
    assets: [Mutex<Option<Arc<Assets>>>; 3],
    v1_senders: [Mutex<Option<tokio::sync::mpsc::Sender<V1Request>>>; 3],
    v1_joins: Mutex<Option<Vec<thread::JoinHandle<()>>>>,
}

impl Registry {
    pub fn start(
        default_assets: Arc<Assets>,
        state_dir: &Path,
        config: RuntimeConfig,
    ) -> Result<Arc<Self>, String> {
        let default = default_assets.backend();
        let mut registry = Self::new(default, state_dir, config);
        registry.assets[default.index()] = Mutex::new(Some(default_assets));
        registry.v1_sender(default)?;
        Ok(Arc::new(registry))
    }

    fn new(default: Backend, state_dir: &Path, config: RuntimeConfig) -> Self {
        Self {
            default,
            config: Arc::new(config),
            state_dir: state_dir.to_path_buf(),
            assets: std::array::from_fn(|_| Mutex::new(None)),
            v1_senders: std::array::from_fn(|_| Mutex::new(None)),
            v1_joins: Mutex::new(Some(Vec::new())),
        }
    }

    pub const fn default_backend(&self) -> Backend {
        self.default
    }

    pub fn assets(&self, backend: Backend) -> Result<Arc<Assets>, String> {
        let mut slot = self.assets[backend.index()]
            .lock()
            .map_err(|_| "registry lock poisoned")?;
        if let Some(existing) = &*slot {
            return Ok(existing.clone());
        }
        let loaded = Arc::new(
            backend
                .load(backend.default_binary_path())
                .map_err(|e| e.to_string())?,
        );
        *slot = Some(loaded.clone());
        Ok(loaded)
    }

    pub fn existing_v1_sender(
        &self,
        backend: Backend,
    ) -> Option<tokio::sync::mpsc::Sender<V1Request>> {
        self.v1_senders[backend.index()]
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    pub fn v1_sender(
        &self,
        backend: Backend,
    ) -> Result<tokio::sync::mpsc::Sender<V1Request>, String> {
        if let Some(existing) = self.existing_v1_sender(backend) {
            return Ok(existing);
        }
        let assets = self.assets(backend)?;
        let mut joins = self.v1_joins.lock().map_err(|_| "registry lock poisoned")?;
        let Some(joins) = &mut *joins else {
            return Err("server shutting down".into());
        };
        if let Some(existing) = self.existing_v1_sender(backend) {
            return Ok(existing);
        }
        let dir = v1_state_dir(&self.state_dir, self.default, backend);
        let worker = V1Worker::start(assets, &dir, self.config.clone())?;
        *self.v1_senders[backend.index()]
            .lock()
            .map_err(|_| "registry lock poisoned")? = Some(worker.sender.clone());
        joins.push(worker.join);
        Ok(worker.sender)
    }

    pub fn shutdown(&self) -> Result<(), &'static str> {
        let joins = self
            .v1_joins
            .lock()
            .map_err(|_| "registry lock poisoned")?
            .take()
            .unwrap_or_default();
        for slot in &self.v1_senders {
            if let Ok(mut guard) = slot.lock() {
                *guard = None;
            }
        }
        for join in joins {
            join.join().map_err(|_| "V1 worker panicked")?;
        }
        Ok(())
    }
}

fn v1_state_dir(state_dir: &Path, default: Backend, backend: Backend) -> PathBuf {
    let sub_dir = state_dir.join(backend.name());
    if backend == default && !sub_dir.join("identity.json").exists() {
        state_dir.to_path_buf()
    } else {
        sub_dir
    }
}

pub type Reply = Result<Value, &'static str>;
pub type V1Request = oneshot::Sender<Reply>;
#[derive(Debug)]
struct V1Worker {
    sender: tokio::sync::mpsc::Sender<V1Request>,
    join: thread::JoinHandle<()>,
}
impl V1Worker {
    fn start(
        assets: Arc<Assets>,
        directory: &Path,
        config: Arc<RuntimeConfig>,
    ) -> Result<Self, String> {
        let store = Store::open(directory, assets.name()).map_err(|e| e.to_string())?;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<V1Request>(4);
        let (ready, result) = mpsc::sync_channel(1);
        let join = thread::Builder::new()
            .name(format!("adi-v1-{}", assets.name()))
            .spawn(move || {
                let initialized = (|| -> provisioning::Result<_> {
                    let (identifier, mut runtime, saved_headers) = match store.load()? {
                        Some((id, bytes, headers)) => {
                            (id, Device::restore(&assets, id, &bytes)?, Some(headers))
                        }
                        None => {
                            let mut id = [0; 16];
                            getrandom::fill(&mut id).map_err(|_| "random source failed")?;
                            let runtime = Device::new(&assets, id)?;
                            (id, runtime, None)
                        }
                    };
                    let headers = HeaderIdentity::with_profile(
                        identifier,
                        saved_headers,
                        assets.backend(),
                        &config,
                    );
                    if !runtime.is_machine_provisioned()? {
                        runtime.provision(
                            identifier,
                            headers.provisioning_headers(&config.client_app_name),
                        )?;
                        store.save(identifier, &runtime.export_state(identifier)?, &headers)?;
                    }
                    if !runtime.is_machine_provisioned()? || runtime.routing()? == 0 {
                        return Err("saved device is not provisioned or has no routing".into());
                    }
                    Ok((identifier, runtime, headers))
                })();
                let (identifier, mut runtime, headers) = match initialized {
                    Ok(v) => {
                        let _ = ready.send(Ok(()));
                        v
                    }
                    Err(e) => {
                        let _ = ready.send(Err(e.to_string()));
                        return;
                    }
                };
                while let Some(reply) = receiver.blocking_recv() {
                    if reply.is_closed() {
                        continue;
                    }
                    let result = (|| -> provisioning::Result<_> {
                        if !runtime.is_machine_provisioned()? {
                            runtime.provision(
                                identifier,
                                headers.provisioning_headers(&config.client_app_name),
                            )?;
                            store.save(identifier, &runtime.export_state(identifier)?, &headers)?;
                        }
                        let (mid, otp) = runtime.request_otp()?;
                        let routing = runtime.routing()?;
                        if routing == 0 {
                            return Err("missing routing".into());
                        }
                        let value = headers.v1_response(&config, &mid, &otp, routing)?;
                        // Commit state before publishing the OTP, even if the HTTP client disconnected.
                        store.save(identifier, &runtime.export_state(identifier)?, &headers)?;
                        Ok(value)
                    })();
                    match result {
                        Ok(value) => {
                            let _ = reply.send(Ok(value));
                        }
                        Err(e) => {
                            eprintln!("V1 worker ({}) error: {e}", assets.name());
                            let _ = reply
                                .send(Err("V1 generation or persistence failed; restart required"));
                            // Never continue after state save or emulator failure with uncertain state.
                            break;
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        match result.recv() {
            Ok(Ok(())) => Ok(Self { sender, join }),
            Ok(Err(message)) => {
                let _ = join.join();
                Err(message)
            }
            Err(_) => {
                let _ = join.join();
                Err("V1 worker stopped during startup".into())
            }
        }
    }
}

impl HeaderIdentity {
    fn with_profile(
        id: [u8; 16],
        saved: Option<Self>,
        backend: Backend,
        config: &RuntimeConfig,
    ) -> Self {
        let profile = config.backend(backend).profile();
        let (device_id, local_user_id, saved_serial) = match saved {
            Some(saved) => (saved.device_id, saved.local_user_id, Some(saved.serial)),
            None => (
                Identifier::from_bytes(id).uuid(),
                provisioning::local_user_id(id),
                None,
            ),
        };
        Self {
            device_id,
            local_user_id,
            serial: config.resolve_serial(saved_serial),
            client_info: profile.client_info.into(),
            user_agent: profile.user_agent.into(),
        }
    }

    fn provisioning_headers<'a>(
        &'a self,
        client_app_name: &'a str,
    ) -> provisioning::ProvisioningHeaders<'a> {
        provisioning::ProvisioningHeaders {
            profile: ClientInfo {
                client_info: &self.client_info,
                user_agent: &self.user_agent,
            },
            serial: &self.serial,
            client_app_name,
        }
    }

    fn v1_response(
        &self,
        config: &RuntimeConfig,
        mid: &[u8],
        otp: &[u8],
        routing: u64,
    ) -> provisioning::Result<Value> {
        Ok(serde_json::to_value(V1Headers {
            otp: &STANDARD.encode(otp),
            machine_id: &STANDARD.encode(mid),
            routing: &routing.to_string(),
            local_user_id: &self.local_user_id,
            serial: &self.serial,
            device_id: &self.device_id,
            client_time: &provisioning::client_time()?,
            timezone: &config.timezone,
            locale: &config.locale,
            client_info: &self.client_info,
            user_agent: &self.user_agent,
            client_app_name: &config.client_app_name,
        })?)
    }
}

pub fn headers(
    assets: &Assets,
    identifier: Identifier,
    bytes: &[u8],
    fallback: Option<NonZeroU64>,
) -> Reply {
    let mut runtime = Device::restore(assets, identifier.bytes(), bytes)
        .map_err(|_| "state restoration or OTP generation failed")?;
    let routing = resolve_routing(None, || runtime.routing(), fallback)?;
    let (mid, otp) = runtime
        .request_otp()
        .map_err(|_| "state restoration or OTP generation failed")?;
    Ok(serde_json::to_value(ServerMessage::Headers {
        otp: &STANDARD.encode(otp),
        machine_id: &STANDARD.encode(mid),
        routing: &routing.to_string(),
    })
    .expect("ServerMessage serializes"))
}

fn resolve_routing(
    client_routing: Option<u64>,
    native_routing: impl FnOnce() -> provisioning::Result<u64>,
    fallback: Option<NonZeroU64>,
) -> Result<u64, &'static str> {
    if let Some(client) = client_routing {
        return NonZeroU64::new(client)
            .map(NonZeroU64::get)
            .ok_or("invalid client routing");
    }
    NonZeroU64::new(native_routing().map_err(|_| "native routing lookup failed")?)
        .or(fallback)
        .map(NonZeroU64::get)
        .ok_or("no routing available; forward Apple's X-Apple-I-MD-RINFO")
}

#[derive(Debug)]
pub struct Context {
    runtime: Device,
    identifier: [u8; 16],
    pending: Option<u32>,
    fallback: Option<NonZeroU64>,
}
impl Context {
    pub fn new(
        assets: &Assets,
        identifier: Identifier,
        fallback: Option<NonZeroU64>,
    ) -> provisioning::Result<Self> {
        Ok(Self {
            runtime: Device::new(assets, identifier.bytes())?,
            identifier: identifier.bytes(),
            pending: None,
            fallback,
        })
    }
}
impl ProvisioningContext for Context {
    // Only fixed, redacted messages can reach the WebSocket client.
    type Error = &'static str;
    fn start(&mut self, spim: &[u8]) -> Result<Vec<u8>, Self::Error> {
        let (cpim, session) = self
            .runtime
            .start(spim)
            .map_err(|_| "start provisioning failed")?;
        self.pending = Some(session);
        Ok(cpim)
    }
    fn finish(
        &mut self,
        ptm: &[u8],
        tk: &[u8],
        routing: Option<u64>,
    ) -> Result<Vec<u8>, Self::Error> {
        let session = self.pending.ok_or("no pending session")?;
        self.runtime
            .finish(session, ptm, tk)
            .map_err(|_| "end provisioning failed")?;
        self.pending = None;
        // Native completion may populate routing; inspect it only after consuming the handle.
        let routing = resolve_routing(routing, || self.runtime.routing(), self.fallback)?;
        self.runtime
            .set_routing(routing)
            .map_err(|_| "saving routing failed")?;
        self.runtime
            .export_state(self.identifier)
            .map_err(|_| "state export failed")
    }
    fn finish_error_message(error: &Self::Error) -> &'static str {
        error
    }
    fn cancel(&mut self) {
        if let Some(session) = self.pending.take() {
            let _ = self.runtime.cancel(session);
        }
    }
}
impl Drop for Context {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Debug)]
pub enum Assets {
    Macos(adi_macos::Binary),
    Android(adi_android::Libraries),
    Windows(adi_windows::Binary),
}
impl Assets {
    pub const fn backend(&self) -> Backend {
        match self {
            Self::Macos(_) => Backend::Macos,
            Self::Android(_) => Backend::Android,
            Self::Windows(_) => Backend::Windows,
        }
    }
    pub const fn name(&self) -> &'static str {
        self.backend().name()
    }
}
#[derive(Debug)]
enum Device {
    Macos(adi_macos::Runtime),
    Android(adi_android::Runtime),
    Windows(adi_windows::Runtime),
}
impl Device {
    fn new(assets: &Assets, id: [u8; 16]) -> provisioning::Result<Self> {
        Ok(match assets {
            Assets::Windows(b) => {
                let mut r = adi_windows::Runtime::new(b)?;
                if r.initialize()? < 0 {
                    return Err("Windows ADI initialization failed".into());
                }
                Self::Windows(r)
            }
            Assets::Macos(b) => {
                let mut r = adi_macos::Runtime::new(b)?;
                r.boot()?;
                Self::Macos(r)
            }
            Assets::Android(b) => Self::Android(adi_android::Runtime::new(
                b,
                Identifier::from_bytes(id),
                None,
            )?),
        })
    }
    fn restore(assets: &Assets, id: [u8; 16], state: &[u8]) -> provisioning::Result<Self> {
        Ok(match assets {
            Assets::Macos(b) => Self::Macos(adi_macos::Runtime::restore(b, id, state)?),
            Assets::Windows(b) => Self::Windows(adi_windows::Runtime::restore(b, id, state)?),
            Assets::Android(b) => Self::Android(adi_android::Runtime::new(
                b,
                Identifier::from_bytes(id),
                Some(state),
            )?),
        })
    }
    fn provision(
        &mut self,
        id: [u8; 16],
        headers: provisioning::ProvisioningHeaders<'_>,
    ) -> provisioning::Result<()> {
        let (exchange, spim) = provisioning::Exchange::start_with_headers(id, headers)?;
        let (cpim, session) = self.start(&spim)?;
        let result = (|| -> provisioning::Result<_> {
            let finish = exchange.finish(&cpim)?;
            self.finish(session, &finish.ptm, &finish.tk)?;
            Ok(finish.routing)
        })();
        let routing = match result {
            Ok(r) => r,
            Err(e) => {
                let _ = self.cancel(session);
                return Err(e);
            }
        };
        self.set_routing(routing)?;
        if !self.is_machine_provisioned()? || self.routing()? == 0 {
            return Err("device provisioning did not complete".into());
        }
        Ok(())
    }
    fn is_machine_provisioned(&mut self) -> provisioning::Result<bool> {
        Ok(match self {
            Self::Macos(r) => r.is_machine_provisioned(DSID)?,
            Self::Android(r) => r.is_machine_provisioned()?,
            Self::Windows(r) => r.is_provisioned()?,
        })
    }
    fn routing(&mut self) -> provisioning::Result<u64> {
        Ok(match self {
            Self::Macos(r) => r.routing(DSID)?,
            Self::Android(r) => r.routing()?,
            Self::Windows(r) => r.routing()?,
        })
    }
    fn set_routing(&mut self, n: u64) -> provisioning::Result<()> {
        match self {
            Self::Macos(r) => r.set_routing(DSID, n)?,
            Self::Android(r) => r.set_routing(n)?,
            Self::Windows(r) => r.set_routing(n)?,
        };
        Ok(())
    }
    fn start(&mut self, spim: &[u8]) -> provisioning::Result<(Vec<u8>, u32)> {
        Ok(match self {
            Self::Macos(r) => r.start_provisioning(DSID, spim)?,
            Self::Android(r) => r.start_provisioning(spim)?,
            Self::Windows(r) => r.start_provisioning(spim)?,
        })
    }
    fn finish(&mut self, s: u32, p: &[u8], t: &[u8]) -> provisioning::Result<()> {
        match self {
            Self::Macos(r) => r.finish_provisioning(s, p, t)?,
            Self::Android(r) => r.finish_provisioning(s, p, t)?,
            Self::Windows(r) => r.finish_provisioning(s, p, t)?,
        };
        Ok(())
    }
    fn cancel(&mut self, s: u32) -> provisioning::Result<()> {
        match self {
            Self::Macos(r) => r.cancel_provisioning(s)?,
            Self::Android(r) => r.cancel_provisioning(s)?,
            Self::Windows(r) => r.cancel_provisioning(s)?,
        };
        Ok(())
    }
    fn request_otp(&mut self) -> provisioning::Result<(Vec<u8>, Vec<u8>)> {
        Ok(match self {
            Self::Macos(r) => r.request_otp(DSID)?,
            Self::Android(r) => r.request_otp()?,
            Self::Windows(r) => r.request_otp()?,
        })
    }
    fn export_state(&self, id: [u8; 16]) -> provisioning::Result<Vec<u8>> {
        Ok(match self {
            Self::Macos(r) => r.export_state(id)?,
            Self::Android(r) => r.export_state()?,
            Self::Windows(r) => r.export_state(id)?,
        })
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::Store;
    use super::{
        Assets, Backend, Context, Device, HeaderIdentity, Identifier, Path, ProvisioningContext,
        Registry, RuntimeConfig, provisioning, resolve_routing, v1_state_dir,
    };

    #[test]
    fn finish_routing_prefers_client_then_native_then_backend_fallback() {
        let config = RuntimeConfig::from_lookup(|name| {
            (name == "ANISETTE_MACOS_V3_ROUTING").then(|| "17".into())
        })
        .unwrap();
        let fallback = config.backend(Backend::Macos).v3_fallback;
        assert_eq!(
            resolve_routing(Some(99), || panic!("client supplied routing"), fallback),
            Ok(99)
        );
        assert!(resolve_routing(Some(0), || Ok(42), fallback).is_err());
        assert_eq!(resolve_routing(None, || Ok(42), fallback), Ok(42));
        assert_eq!(resolve_routing(None, || Ok(0), fallback), Ok(17));
        assert!(resolve_routing(None, || Err("ADI failed".into()), fallback).is_err());
        assert_eq!(
            resolve_routing(None, || Ok(0), None),
            Err("no routing available; forward Apple's X-Apple-I-MD-RINFO")
        );
    }

    #[tokio::test]
    async fn queried_profiles_match_v1_and_provisioning_without_starting_v1() {
        let root = tempfile::tempdir().unwrap();
        let config = RuntimeConfig::from_lookup(|key| match key {
            "ANISETTE_SERIAL_NUMBER" => Some("serial".into()),
            "ANISETTE_TIMEZONE" => Some("Etc/GMT+2".into()),
            "ANISETTE_LOCALE" => Some("fr_FR".into()),
            "ANISETTE_CLIENT_APP_NAME" => Some("Example".into()),
            key if key.ends_with("_CLIENT_INFO") || key.ends_with("_USER_AGENT") => {
                Some(key.into())
            }
            _ => None,
        })
        .unwrap();
        let registry = std::sync::Arc::new(Registry::new(Backend::Windows, root.path(), config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let app = crate::http::App::new(registry.clone(), stopping);
        let server = tokio::spawn(crate::http::serve(listener, app, stop.clone()));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (backend, query, prefix) in [
            (Backend::Windows, "", "ANISETTE_WINDOWS"),
            (Backend::Macos, "?backend=macos", "ANISETTE_MACOS"),
            (Backend::Android, "?backend=android", "ANISETTE_ANDROID"),
            (Backend::Windows, "?backend=windows", "ANISETTE_WINDOWS"),
        ] {
            let url = format!("http://{addr}/v3/client_info{query}");
            let get = client
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert_eq!(get.headers()["content-type"], "application/json");
            let body = get.bytes().await.unwrap();
            let v3: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let head = client
                .head(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert_eq!(head.headers()["content-length"], body.len().to_string());
            assert_eq!(head.headers()["content-type"], "application/json");
            assert!(head.bytes().await.unwrap().is_empty());
            let identity = HeaderIdentity::with_profile([7; 16], None, backend, &registry.config);
            let apple = identity.provisioning_headers(&registry.config.client_app_name);
            let v1 = identity
                .v1_response(&registry.config, b"mid", b"otp", 42)
                .unwrap();
            assert_eq!(v3["client_info"], format!("{prefix}_CLIENT_INFO"));
            assert_eq!(v3["user_agent"], format!("{prefix}_USER_AGENT"));
            assert_eq!(v3["client_info"], apple.profile.client_info);
            assert_eq!(v3["user_agent"], apple.profile.user_agent);
            assert_eq!(v3["client_info"], v1["X-MMe-Client-Info"]);
            assert_eq!(v3["user_agent"], v1["User-Agent"]);
            assert_eq!(v1["X-Apple-I-SRL-NO"], "serial");
            assert_eq!(v1["X-Apple-I-TimeZone"], "Etc/GMT+2");
            assert_eq!(v1["X-Apple-Locale"], "fr_FR");
            assert_eq!(v1["X-Apple-Client-App-Name"], "Example");
            assert!(registry.existing_v1_sender(backend).is_none());
            assert!(registry.assets[backend.index()].lock().unwrap().is_none());
        }
        assert!(root.path().read_dir().unwrap().next().is_none());
        stop.send(true).unwrap();
        server.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn restored_v1_identity_preserves_serial_until_explicitly_overridden() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("device");
        let id = [1; 16];
        let original = HeaderIdentity {
            device_id: Identifier::from_bytes([2; 16]).uuid(),
            local_user_id: provisioning::local_user_id([3; 16]),
            serial: "legacy serial".into(),
            client_info: "<Legacy>".into(),
            user_agent: "Legacy/1".into(),
        };
        Store::open(&dir, "macos")
            .unwrap()
            .save(id, b"opaque saved ADI", &original)
            .unwrap();
        for (serial_override, expected) in [
            (None, "legacy serial"),
            (Some("new serial"), "new serial"),
            (None, "new serial"),
            (Some("0"), "0"),
        ] {
            let config = RuntimeConfig::from_lookup(|key| match key {
                "ANISETTE_MACOS_CLIENT_INFO" => Some("<Configured>".into()),
                "ANISETTE_MACOS_USER_AGENT" => Some("Configured/1".into()),
                "ANISETTE_SERIAL_NUMBER" => serial_override.map(Into::into),
                _ => None,
            })
            .unwrap();
            let store = Store::open(&dir, "macos").unwrap();
            let (id, adi, saved) = store.load().unwrap().unwrap();
            let headers = HeaderIdentity::with_profile(id, Some(saved), Backend::Macos, &config);
            let v1 = headers.v1_response(&config, b"mid", b"otp", 42).unwrap();
            assert_eq!(v1["X-Apple-I-SRL-NO"], expected);
            assert_eq!(
                headers.provisioning_headers(&config.client_app_name).serial,
                expected
            );
            store.save(id, &adi, &headers).unwrap();
        }
        let (restored, adi, headers) = Store::open(&dir, "macos").unwrap().load().unwrap().unwrap();
        assert_eq!(restored, [1; 16]);
        assert_eq!(adi, b"opaque saved ADI");
        assert_eq!(headers.device_id, original.device_id);
        assert_eq!(headers.local_user_id, original.local_user_id);
        assert_eq!(headers.client_info, "<Configured>");
        assert_eq!(headers.user_agent, "Configured/1");
        assert_eq!(headers.serial, "0");
    }

    #[test]
    fn v1_state_dir_preserves_root_for_default_and_isolates_other_backends() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path();
        assert_eq!(
            v1_state_dir(state, Backend::Android, Backend::Android),
            state
        );
        assert_eq!(
            v1_state_dir(state, Backend::Android, Backend::Macos),
            state.join("macos")
        );
        assert_eq!(
            v1_state_dir(state, Backend::Android, Backend::Windows),
            state.join("windows")
        );
        let android_sub = state.join("android");
        std::fs::create_dir_all(&android_sub).unwrap();
        std::fs::write(android_sub.join("identity.json"), "{}").unwrap();
        assert_eq!(
            v1_state_dir(state, Backend::Android, Backend::Android),
            android_sub
        );
    }
    #[test]
    #[ignore = "requires ANISETTE_MACOS_BINARY, Apple network and permitted Unicorn JIT"]
    fn live_missing_routing_checks_completed_native_state() {
        let mac = std::env::var_os("ANISETTE_MACOS_BINARY").unwrap();
        // Exercise the no-fallback error path explicitly, even on builds with a macOS fallback.
        let assets = Assets::Macos(adi_macos::Binary::open(Path::new(&mac)).unwrap());
        let mut id = [0; 16];
        getrandom::fill(&mut id).unwrap();
        let mut context = Context::new(&assets, Identifier::from_bytes(id), None).unwrap();
        let (exchange, spim) =
            provisioning::Exchange::start(id, assets.backend().compiled_profile()).unwrap();
        let cpim = context.start(&spim).unwrap();
        let finish = exchange.finish(&cpim).unwrap();
        assert_eq!(
            context.finish(&finish.ptm, &finish.tk, None).unwrap_err(),
            "no routing available; forward Apple's X-Apple-I-MD-RINFO"
        );
        assert!(context.pending.is_none());
        assert!(context.runtime.is_machine_provisioned().unwrap());
        assert_eq!(context.runtime.routing().unwrap(), 0);
        context.cancel();
        context.runtime.set_routing(finish.routing).unwrap();
        assert!(!context.runtime.request_otp().unwrap().1.is_empty());
    }
    #[test]
    #[ignore = "requires all three ANISETTE binary paths, Apple network and permitted Unicorn JIT"]
    fn live_cancel_releases_each_real_backend() {
        let path = |name| {
            std::env::var_os(name)
                .map(std::path::PathBuf::from)
                .unwrap()
        };
        let assets = [
            Assets::Android(adi_android::Libraries::open(&path("ANISETTE_ANDROID_LIBS")).unwrap()),
            Assets::Macos(adi_macos::Binary::open(&path("ANISETTE_MACOS_BINARY")).unwrap()),
            Assets::Windows(adi_windows::Binary::open(&path("ANISETTE_WINDOWS_BINARY")).unwrap()),
        ];
        for assets in assets {
            let mut id = [0; 16];
            getrandom::fill(&mut id).unwrap();
            let mut device = Device::new(&assets, id).unwrap();
            let (_, spim) =
                provisioning::Exchange::start(id, assets.backend().compiled_profile()).unwrap();
            let (_, handle) = device.start(&spim).unwrap();
            device.cancel(handle).unwrap();
            assert!(!device.is_machine_provisioned().unwrap());
            // Reuse the same VM to detect stale native handles after cancellation.
            let (_, handle) = device.start(&spim).unwrap();
            device.cancel(handle).unwrap();
            assert!(!device.is_machine_provisioned().unwrap());
        }
    }
}
