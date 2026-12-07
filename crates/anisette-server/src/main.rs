mod backend;
mod config;
mod http;
#[cfg(test)]
mod live_tests;
mod store;
use backend::Backend;
use clap::Parser;
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Rust anisette service with Android, macOS and Windows ADI backends"
)]
struct Args {
    #[arg(long, value_enum, default_value = "android")]
    backend: Backend,
    #[arg(long, env = "ANISETTE_LISTEN", default_value = "127.0.0.1:6969")]
    listen: SocketAddr,
    /// Override the backend's bundled binary path under /assets; never downloaded at startup.
    #[arg(long)]
    binary: Option<PathBuf>,
    #[arg(long, env = "ANISETTE_STATE_DIR", default_value = "data")]
    state_dir: PathBuf,
    /// Verify the backend binary files and exit without network or state access.
    #[arg(long)]
    check: bool,
}

impl Args {
    fn binary_path(&self) -> &Path {
        self.binary
            .as_deref()
            .unwrap_or_else(|| self.backend.default_binary_path())
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = config::RuntimeConfig::from_env()?;
    let path = args.binary_path();
    let assets = Arc::new(args.backend.load(path)?);
    if args.check {
        println!("{} backend binaries verified", assets.name());
        return Ok(());
    }
    let registry = backend::Registry::start(assets, &args.state_dir, config)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(args.listen).await?;
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let app = http::App::new(registry.clone(), stopping);
        eprintln!(
            "Listening on {}; default backend={}; override per request with ?backend=android|macos|windows",
            listener.local_addr()?,
            registry.default_backend().name()
        );
        let server = http::serve(listener, app, stop.clone());
        tokio::pin!(server);
        tokio::select! {
            result = &mut server => result,
            _ = shutdown_signal() => {
                let _ = stop.send(true);
                server.await
            }
        }
    });
    registry.shutdown()?;
    result?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            },
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::{Args, Backend, Parser, Path, SocketAddr};

    #[test]
    fn backend_selects_bundled_binary_unless_overridden() {
        let args = Args::try_parse_from(["server"]).unwrap();
        assert_eq!(args.backend, Backend::Android);
        assert_eq!(args.binary_path(), Path::new("/assets"));
        for (backend, binary) in [
            ("android", "/assets"),
            ("macos", "/assets/CoreADI-26.x86_64"),
            ("windows", "/assets/CoreADI.dll"),
        ] {
            let args = Args::try_parse_from(["server", "--backend", backend]).unwrap();
            assert_eq!(args.binary_path(), Path::new(binary));
            let args = Args::try_parse_from([
                "server",
                "--backend",
                backend,
                "--binary",
                "/custom/binary",
                "--listen",
                "127.0.0.1:7000",
                "--state-dir",
                "/custom/state",
            ])
            .unwrap();
            assert_eq!(args.binary_path(), Path::new("/custom/binary"));
            assert_eq!(args.listen, "127.0.0.1:7000".parse::<SocketAddr>().unwrap());
            assert_eq!(args.state_dir, Path::new("/custom/state"));
        }
    }

    #[test]
    fn cli_defaults_and_validation() {
        assert!(
            Args::try_parse_from(["server"])
                .unwrap()
                .listen
                .ip()
                .is_loopback()
        );
        for name in ["android", "macos", "windows"] {
            assert!(Args::try_parse_from(["server", "--backend", name]).is_ok());
        }
        assert!(Args::try_parse_from(["server", "--check"]).unwrap().check);
        assert!(!Args::try_parse_from(["server"]).unwrap().check);
        assert!(Args::try_parse_from(["server", "--backend", "fake"]).is_err());
        assert!(Args::try_parse_from(["server", "--listen", "bad-address"]).is_err());
    }
}
