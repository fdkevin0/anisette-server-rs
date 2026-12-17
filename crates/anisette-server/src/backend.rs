use crate::{
    config::RuntimeConfig,
    store::{HeaderIdentity, Store},
};
use anisette::provisioning::{self, ProvisioningHeaders};
use anisette::{
    protocol::{ClientInfo, DSID, Identifier, ServerMessage, V1Headers},
    session::ProvisioningContext,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::ValueEnum;
use once_cell::sync::OnceCell;
use serde_json::Value;
use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
};
use tokio::sync::{mpsc::Sender, oneshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Backend {
    Android,
    Macos,
    Windows,
}

impl Backend {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Android => "android",
            Self::Macos => "macos",
            Self::Windows => "windows",
        }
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
            Self::Macos => adi_macos::PROFILE,
            Self::Android => adi_android::PROFILE,
            // Windows CoreADI comes from iTunes; GSA rejects `com.apple.akd` with HTML 403
            // for this anisette, and Windows CFNetwork omits the `Darwin/...` suffix.
            Self::Windows => adi_windows::PROFILE,
        }
    }

    pub fn load(self, path: &Path) -> provisioning::Result<Assets> {
        Ok(match self {
            Self::Macos => Assets::Macos(adi_macos::Binary::open(path)?),
            Self::Android => Assets::Android(adi_android::Libraries::open(path)?),
            Self::Windows => Assets::Windows(adi_windows::Binary::open(path)?),
        })
    }
}

pub const RESTORE_ERROR: &str = "state restoration or OTP generation failed";

struct V1State {
    state_dir: PathBuf,
    workers: [OnceCell<V1Worker>; 3],
}

pub struct Registry {
    pub default: Backend,
    pub config: Arc<RuntimeConfig>,
    assets: [OnceCell<Arc<Assets>>; 3],
    v1: Option<V1State>,
}

impl Registry {
    pub fn start(
        default_assets: Arc<Assets>,
        state_dir: &Path,
        config: RuntimeConfig,
    ) -> provisioning::Result<Arc<Self>> {
        let default = default_assets.backend();
        let mut registry = Self::new(default, state_dir, config);
        registry.assets[default as usize] = OnceCell::with_value(default_assets);
        registry.v1_sender(default)?;
        Ok(Arc::new(registry))
    }

    pub fn start_v3_only(default_assets: Arc<Assets>, config: RuntimeConfig) -> Arc<Self> {
        let default = default_assets.backend();
        let mut registry = Self {
            default,
            config: Arc::new(config),
            assets: Default::default(),
            v1: None,
        };
        registry.assets[default as usize] = OnceCell::with_value(default_assets);
        Arc::new(registry)
    }

    pub(crate) fn new(default: Backend, state_dir: &Path, config: RuntimeConfig) -> Self {
        Self {
            default,
            config: Arc::new(config),
            assets: Default::default(),
            v1: Some(V1State {
                state_dir: state_dir.to_path_buf(),
                workers: Default::default(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_v3_only(default: Backend, config: RuntimeConfig) -> Self {
        Self {
            default,
            config: Arc::new(config),
            assets: Default::default(),
            v1: None,
        }
    }

    pub fn v1_enabled(&self) -> bool {
        self.v1.is_some()
    }

    fn assets(&self, backend: Backend) -> provisioning::Result<&Arc<Assets>> {
        self.assets[backend as usize]
            .get_or_try_init(|| backend.load(backend.default_binary_path()).map(Arc::new))
    }

    pub fn v3_device(
        &self,
        backend: Backend,
        id: Identifier,
        state: Option<Vec<u8>>,
    ) -> Result<Device, &'static str> {
        self.assets(backend)
            .map_err(|_| "requested backend unavailable")?
            .device(id.bytes(), state.as_deref(), &self.config)
            .map_err(|_| RESTORE_ERROR)
    }

    pub fn existing_v1_sender(&self, backend: Backend) -> Option<V1Sender> {
        self.v1.as_ref()?.workers[backend as usize]
            .get()
            .map(|worker| worker.sender.clone())
    }

    pub fn v1_sender(&self, backend: Backend) -> provisioning::Result<V1Sender> {
        let v1 = self.v1.as_ref().ok_or("V1 endpoints are disabled")?;
        v1.workers[backend as usize]
            .get_or_try_init(|| V1Worker::start(self, &v1.state_dir, backend))
            .map(|worker| worker.sender.clone())
    }

    // Call after the async runtime has dropped all request and WebSocket tasks.
    pub fn shutdown(self: Arc<Self>) -> Result<(), &'static str> {
        let registry = Arc::into_inner(self).ok_or("server still in use")?;
        let Some(v1) = registry.v1 else {
            return Ok(());
        };
        // Collect join handles first so every worker's sender drops before waiting on any one.
        let joins: Vec<_> = v1
            .workers
            .into_iter()
            .filter_map(OnceCell::into_inner)
            .map(|worker| worker.join)
            .collect();
        let mut panicked = false;
        for join in joins {
            if join.join().is_err() {
                panicked = true;
            }
        }
        if panicked {
            Err("V1 worker panicked")
        } else {
            Ok(())
        }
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

type V1Sender = Sender<oneshot::Sender<Value>>;
struct V1Worker {
    sender: V1Sender,
    join: thread::JoinHandle<()>,
}
impl V1Worker {
    fn start(
        registry: &Registry,
        state_dir: &Path,
        backend: Backend,
    ) -> provisioning::Result<Self> {
        let assets = registry.assets(backend)?.clone();
        let config = registry.config.clone();
        let dir = v1_state_dir(state_dir, registry.default, backend);
        let store = Store::open(&dir, backend.name())?;
        let (ready, startup) = mpsc::sync_channel(1);
        let join = thread::Builder::new()
            .name(format!("adi-v1-{}", backend.name()))
            .spawn(move || {
                // Publishing the request sender is the worker's startup handshake.
                if let Err(e) = Self::run(&assets, store, &config, &ready)
                    && ready.send(Err(e.to_string())).is_err()
                {
                    eprintln!("V1 worker ({}) error: {e}", backend.name());
                }
            })?;
        match startup
            .recv()
            .unwrap_or_else(|_| Err("V1 worker stopped during startup".into()))
        {
            Ok(sender) => Ok(Self { sender, join }),
            Err(error) => {
                let _ = join.join();
                Err(error.into())
            }
        }
    }

    fn run(
        assets: &Assets,
        store: Store,
        config: &RuntimeConfig,
        ready: &mpsc::SyncSender<Result<V1Sender, String>>,
    ) -> provisioning::Result<()> {
        let (mut device, saved) = match store.load()? {
            Some((id, bytes, headers)) => (assets.device(id, Some(&bytes), config)?, Some(headers)),
            None => {
                let mut id = [0; 16];
                getrandom::fill(&mut id).map_err(|_| "random source failed")?;
                (assets.device(id, None, config)?, None)
            }
        };
        let headers = HeaderIdentity::with_profile(device.id, saved, assets.backend(), config);
        let save = |device: &Device| -> provisioning::Result<()> {
            Ok(store.save(device.id, &device.export_state()?, &headers)?)
        };
        let provision = |device: &mut Device| -> provisioning::Result<()> {
            let profile = headers.provisioning_headers(&config.client_app_name);
            let (exchange, spim) = provisioning::Exchange::start_with_headers(device.id, profile)?;
            let cpim = device.start(&spim)?;
            let finish = exchange.finish(&cpim)?;
            device.finish_native(&finish.ptm, &finish.tk)?;
            device.set_routing(finish.routing)?;
            if !device.is_machine_provisioned()? || device.routing()? == 0 {
                return Err("device provisioning did not complete".into());
            }
            save(device)
        };
        if !device.is_machine_provisioned()? {
            provision(&mut device)?;
        } else if device.routing()? == 0 {
            return Err("saved device is not provisioned or has no routing".into());
        }
        let (sender, mut requests) = tokio::sync::mpsc::channel(4);
        ready.send(Ok(sender))?;
        while let Some(reply) = requests.blocking_recv() {
            if reply.is_closed() {
                continue;
            }
            if !device.is_machine_provisioned()? {
                provision(&mut device)?;
            }
            let (mid, otp) = device.request_otp()?;
            let routing = device.routing()?;
            if routing == 0 {
                return Err("missing routing".into());
            }
            let value = headers.v1_response(config, &mid, &otp, routing)?;
            // Commit before publishing the OTP, even if the HTTP client disconnected.
            save(&device)?;
            let _ = reply.send(value);
        }
        Ok(())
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

    fn provisioning_headers<'a>(&'a self, client_app_name: &'a str) -> ProvisioningHeaders<'a> {
        ProvisioningHeaders {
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

fn resolve_routing(
    client_routing: Option<u64>,
    fallback: NonZeroU64,
    native_routing: impl FnOnce() -> provisioning::Result<u64>,
) -> Result<u64, &'static str> {
    match client_routing {
        Some(0) => Err("invalid client routing"),
        Some(value) => Ok(value),
        None => {
            let native = native_routing().map_err(|_| "native routing lookup failed")?;
            Ok(NonZeroU64::new(native).unwrap_or(fallback).get())
        }
    }
}

// Loaded images can be shared. Each active runtime stays on its own worker.
pub enum Platform<A, M, W> {
    Android(A),
    Macos(M),
    Windows(W),
}
pub type Assets = Platform<adi_android::Libraries, adi_macos::Binary, adi_windows::Binary>;
type Runtime = Platform<adi_android::Runtime, adi_macos::Runtime, adi_windows::Runtime>;
impl Assets {
    pub const fn backend(&self) -> Backend {
        match self {
            Self::Macos(_) => Backend::Macos,
            Self::Android(_) => Backend::Android,
            Self::Windows(_) => Backend::Windows,
        }
    }
    fn device(
        &self,
        id: [u8; 16],
        state: Option<&[u8]>,
        config: &RuntimeConfig,
    ) -> provisioning::Result<Device> {
        let runtime = match (self, state) {
            (Assets::Android(binary), state) => Runtime::Android(adi_android::Runtime::new(
                binary,
                Identifier::from_bytes(id),
                state,
            )?),
            (Assets::Macos(binary), Some(state)) => {
                Runtime::Macos(adi_macos::Runtime::restore(binary, id, state)?)
            }
            (Assets::Windows(binary), Some(state)) => {
                Runtime::Windows(adi_windows::Runtime::restore(binary, id, state)?)
            }
            (Assets::Macos(binary), None) => {
                let mut runtime = adi_macos::Runtime::new(binary)?;
                runtime.boot()?;
                Runtime::Macos(runtime)
            }
            (Assets::Windows(binary), None) => {
                let mut runtime = adi_windows::Runtime::new(binary)?;
                if runtime.initialize()? < 0 {
                    return Err("Windows ADI initialization failed".into());
                }
                Runtime::Windows(runtime)
            }
        };
        Ok(Device {
            runtime,
            id,
            v3_fallback: config.backend(self.backend()).v3_fallback,
            pending: None,
        })
    }
}
pub struct Device {
    runtime: Runtime,
    v3_fallback: NonZeroU64,
    id: [u8; 16],
    pending: Option<u32>,
}
// Both V1 exchange failures and abandoned V3 sessions must release their native handle.
impl Drop for Device {
    fn drop(&mut self) {
        self.cancel();
    }
}
type DeviceError = Box<dyn std::error::Error + Send + Sync>;

// Only the macOS daemon takes a DSID on machine calls. Session calls use the same arguments.
macro_rules! native {
    ($device:expr, $method:ident($($arg:expr),*) $(, macos: $dsid:expr)?) => {
        match &mut $device.runtime {
            Runtime::Macos(r) => r.$method($($dsid,)? $($arg),*).map_err(DeviceError::from),
            Runtime::Android(r) => r.$method($($arg),*).map_err(DeviceError::from),
            Runtime::Windows(r) => r.$method($($arg),*).map_err(DeviceError::from),
        }
    };
}

impl Device {
    pub fn v3_headers(mut self) -> provisioning::Result<Value> {
        let routing = resolve_routing(None, self.v3_fallback, || self.routing())?;
        let (mid, otp) = self.request_otp()?;
        Ok(serde_json::to_value(ServerMessage::Headers {
            otp: &STANDARD.encode(otp),
            machine_id: &STANDARD.encode(mid),
            routing: &routing.to_string(),
        })?)
    }
    fn is_machine_provisioned(&mut self) -> provisioning::Result<bool> {
        Ok(match &mut self.runtime {
            Runtime::Macos(r) => r.is_machine_provisioned(DSID)?,
            Runtime::Android(r) => r.is_machine_provisioned()?,
            Runtime::Windows(r) => r.is_provisioned()?,
        })
    }
    fn routing(&mut self) -> provisioning::Result<u64> {
        native!(self, routing(), macos: DSID)
    }
    fn set_routing(&mut self, routing: u64) -> provisioning::Result<()> {
        native!(self, set_routing(routing), macos: DSID)
    }
    fn finish_native(&mut self, ptm: &[u8], tk: &[u8]) -> provisioning::Result<()> {
        let session = self.pending.ok_or("no pending session")?;
        native!(self, finish_provisioning(session, ptm, tk))?;
        self.pending = None;
        Ok(())
    }
    fn try_cancel(&mut self) -> provisioning::Result<()> {
        let Some(session) = self.pending.take() else {
            return Ok(());
        };
        native!(self, cancel_provisioning(session))
    }
    fn request_otp(&mut self) -> provisioning::Result<(Vec<u8>, Vec<u8>)> {
        native!(self, request_otp(), macos: DSID)
    }
    fn export_state(&self) -> provisioning::Result<Vec<u8>> {
        Ok(match &self.runtime {
            Runtime::Macos(r) => r.export_state(self.id)?,
            Runtime::Android(r) => r.export_state()?,
            Runtime::Windows(r) => r.export_state(self.id)?,
        })
    }
}

impl ProvisioningContext for Device {
    type Error = DeviceError;
    fn start(&mut self, spim: &[u8]) -> provisioning::Result<Vec<u8>> {
        if self.pending.is_some() {
            return Err("provisioning session already active".into());
        }
        let (cpim, session) = native!(self, start_provisioning(spim), macos: DSID)?;
        self.pending = Some(session);
        Ok(cpim)
    }
    fn finish(
        &mut self,
        ptm: &[u8],
        tk: &[u8],
        routing: Option<u64>,
    ) -> provisioning::Result<Vec<u8>> {
        self.finish_native(ptm, tk)?;
        // Native completion may populate routing; inspect it only after consuming the handle.
        let routing = resolve_routing(routing, self.v3_fallback, || self.routing())?;
        self.set_routing(routing)?;
        self.export_state()
    }
    fn cancel(&mut self) {
        let _ = self.try_cancel();
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::Store;
    use super::{
        Assets, Backend, HeaderIdentity, Identifier, ProvisioningContext, Registry, RuntimeConfig,
        provisioning, resolve_routing, v1_state_dir,
    };
    use crate::live_tests::{android_assets, macos_assets, windows_assets};

    #[test]
    fn finish_routing_prefers_client_then_native_then_backend_fallback() {
        let defaults = RuntimeConfig::from_pairs([]).unwrap();
        assert_eq!(
            resolve_routing(None, defaults.backend(Backend::Macos).v3_fallback, || Ok(0)),
            Ok(50_660_608)
        );
        let config = RuntimeConfig::from_pairs([("ANISETTE_MACOS_V3_ROUTING", "17")]).unwrap();
        let fallback = config.backend(Backend::Macos).v3_fallback;
        assert_eq!(
            resolve_routing(Some(99), fallback, || panic!("client supplied routing")),
            Ok(99)
        );
        assert!(resolve_routing(Some(0), fallback, || Ok(42)).is_err());
        assert_eq!(resolve_routing(None, fallback, || Ok(42)), Ok(42));
        assert_eq!(resolve_routing(None, fallback, || Ok(0)), Ok(17));
        assert!(resolve_routing(None, fallback, || Err("ADI failed".into())).is_err());
    }

    #[tokio::test]
    async fn profile_selection_is_consistent_and_lazy() -> provisioning::Result<()> {
        let root = tempfile::tempdir()?;
        let mac = r#"<Mac "Quoted"> \path"#;
        let config = RuntimeConfig::from_pairs([
            ("ANISETTE_SERIAL_NUMBER", "serial"),
            ("ANISETTE_TIMEZONE", "Etc/GMT+2"),
            ("ANISETTE_LOCALE", "fr_FR"),
            ("ANISETTE_CLIENT_APP_NAME", "Example"),
            ("ANISETTE_WINDOWS_CLIENT_INFO", "<PC>"),
            ("ANISETTE_WINDOWS_USER_AGENT", "Windows/1"),
            ("ANISETTE_MACOS_CLIENT_INFO", mac),
            ("ANISETTE_MACOS_USER_AGENT", "Mac/2"),
            ("ANISETTE_ANDROID_CLIENT_INFO", "<Phone>"),
            ("ANISETTE_ANDROID_USER_AGENT", "Android/3"),
        ])?;
        let registry = std::sync::Arc::new(Registry::new(Backend::Windows, root.path(), config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (stop, stopping) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(crate::http::accept(listener, registry.clone(), stopping));
        let client = reqwest::Client::builder().no_proxy().build()?;
        let check =
            async |backend, query: &str, info: &str, agent: &str| -> provisioning::Result<()> {
                let url = format!("http://{addr}/v3/client_info{query}");
                let get = client.get(&url).send().await?.error_for_status()?;
                assert_eq!(get.headers()["content-type"], "application/json");
                let body = get.bytes().await?;
                let v3: serde_json::Value = serde_json::from_slice(&body)?;
                let head = client.head(&url).send().await?.error_for_status()?;
                assert_eq!(head.headers()["content-length"], body.len().to_string());
                assert_eq!(head.headers()["content-type"], "application/json");
                assert!(head.bytes().await?.is_empty());
                let identity =
                    HeaderIdentity::with_profile([7; 16], None, backend, &registry.config);
                let apple = identity.provisioning_headers(&registry.config.client_app_name);
                let v1 = identity.v1_response(&registry.config, b"mid", b"otp", 42)?;
                assert_eq!(
                    v3,
                    serde_json::json!({"client_info": info, "user_agent": agent})
                );
                assert_eq!(apple.profile.client_info, info);
                assert_eq!(apple.profile.user_agent, agent);
                assert_eq!(apple.serial, "serial");
                assert_eq!(apple.client_app_name, "Example");
                assert_eq!(v1["X-MMe-Client-Info"], info);
                assert_eq!(v1["User-Agent"], agent);
                assert_eq!(v1["X-Apple-I-SRL-NO"], "serial");
                assert_eq!(v1["X-Apple-I-TimeZone"], "Etc/GMT+2");
                assert_eq!(v1["X-Apple-Locale"], "fr_FR");
                assert_eq!(v1["X-Apple-Client-App-Name"], "Example");
                assert!(registry.existing_v1_sender(backend).is_none());
                assert!(registry.assets[backend as usize].get().is_none());
                Ok(())
            };
        check(Backend::Windows, "", "<PC>", "Windows/1").await?;
        check(Backend::Macos, "?backend=macos", mac, "Mac/2").await?;
        check(Backend::Android, "?backend=android", "<Phone>", "Android/3").await?;
        check(Backend::Windows, "?backend=windows", "<PC>", "Windows/1").await?;
        assert!(root.path().read_dir()?.next().is_none());
        stop.send(()).unwrap();
        server.await?;
        Ok(())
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
        let restore = |config: RuntimeConfig, expected: &str| {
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
        };
        restore(RuntimeConfig::from_pairs([]).unwrap(), "legacy serial");
        restore(
            RuntimeConfig::from_pairs([("ANISETTE_SERIAL_NUMBER", "new serial")]).unwrap(),
            "new serial",
        );
        restore(RuntimeConfig::from_pairs([]).unwrap(), "new serial");
        restore(
            RuntimeConfig::from_pairs([
                ("ANISETTE_MACOS_CLIENT_INFO", "<Configured>"),
                ("ANISETTE_MACOS_USER_AGENT", "Configured/1"),
                ("ANISETTE_SERIAL_NUMBER", "0"),
            ])
            .unwrap(),
            "0",
        );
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
    fn live_macos_native_finish_leaves_routing_unset() {
        let assets = macos_assets();
        let mut id = [0; 16];
        getrandom::fill(&mut id).unwrap();
        let config = RuntimeConfig::from_pairs([]).unwrap();
        let mut device = assets.device(id, None, &config).unwrap();
        let (exchange, spim) =
            provisioning::Exchange::start(id, assets.backend().compiled_profile()).unwrap();
        let cpim = device.start(&spim).unwrap();
        let finish = exchange.finish(&cpim).unwrap();
        device.finish_native(&finish.ptm, &finish.tk).unwrap();
        assert!(device.is_machine_provisioned().unwrap());
        assert_eq!(device.routing().unwrap(), 0);
        device.set_routing(finish.routing).unwrap();
        assert!(!device.request_otp().unwrap().1.is_empty());
    }
    #[test]
    #[ignore = "requires all three ANISETTE binary paths, Apple network and permitted Unicorn JIT"]
    fn live_cancel_releases_each_real_backend() {
        let config = RuntimeConfig::from_pairs([]).unwrap();
        let check_cancel = |assets: &Assets| {
            let mut id = [0; 16];
            getrandom::fill(&mut id).unwrap();
            let mut device = assets.device(id, None, &config).unwrap();
            let (_, spim) =
                provisioning::Exchange::start(id, assets.backend().compiled_profile()).unwrap();
            device.start(&spim).unwrap();
            device.try_cancel().unwrap();
            assert!(!device.is_machine_provisioned().unwrap());
            // Reuse the same VM to detect stale native handles after cancellation.
            device.start(&spim).unwrap();
            device.try_cancel().unwrap();
            assert!(!device.is_machine_provisioned().unwrap());
        };
        check_cancel(&android_assets());
        check_cancel(&macos_assets());
        check_cancel(&windows_assets());
    }
}
