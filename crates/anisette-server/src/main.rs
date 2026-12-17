mod backend;
mod config;
mod http;
#[cfg(test)]
mod live_tests;
mod store;
use backend::Backend;
use clap::Parser;
use std::{net::SocketAddr, path::PathBuf, process::ExitCode, sync::Arc};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Rust anisette service with Android, macOS and Windows ADI backends"
)]
struct Args {
    #[arg(long, env = "ANISETTE_BACKEND", value_enum, default_value = "android")]
    backend: Backend,
    #[arg(long, env = "ANISETTE_LISTEN", default_value = "127.0.0.1:6969")]
    listen: SocketAddr,
    /// Override the selected backend's binary path; never downloaded at startup.
    #[arg(long)]
    binary: Option<PathBuf>,
    #[arg(long, env = "ANISETTE_STATE_DIR", default_value = "data")]
    state_dir: PathBuf,
    /// Disable stateful V1 `/` endpoints and run stateless V3 endpoints only.
    #[arg(
        long,
        env = "ANISETTE_V3_ONLY",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    v3_only: bool,
    /// Verify the backend binary files and exit without network or state access.
    #[arg(long)]
    check: bool,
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

fn run(args: Args) -> anisette::provisioning::Result<()> {
    if args.check {
        let path = config::resolve_binary_path(args.backend, args.binary.as_deref())?;
        args.backend.load(&path)?;
        println!("{} backend binaries verified", args.backend.name());
        return Ok(());
    }
    let cli_binary = args.binary.as_deref().map(|path| (args.backend, path));
    let config = config::RuntimeConfig::from_env(cli_binary)?;
    let assets = Arc::new(
        args.backend
            .load(config.backend(args.backend).binary_path())?,
    );
    let registry = if args.v3_only {
        backend::Registry::start_v3_only(assets, config)
    } else {
        backend::Registry::start(assets, &args.state_dir, config)?
    };
    http::serve(
        registry,
        tokio::net::TcpListener::bind(args.listen),
        shutdown_signal(),
    )
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::{Args, Backend, SocketAddr, config};
    use clap::{CommandFactory, FromArgMatches};
    use std::path::Path;

    fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
        // Strip env bindings on Args so ambient ANISETTE_* variables cannot leak into unit tests.
        let mut argv = vec!["server"];
        argv.extend_from_slice(extra);
        let matches = Args::command()
            .mut_args(|arg| arg.env(None::<&str>))
            .try_get_matches_from(argv)?;
        Args::from_arg_matches(&matches)
    }

    #[test]
    fn backend_selects_bundled_binary_unless_overridden() {
        let resolve = |args: &Args| {
            config::resolve_binary_path_from(args.backend, args.binary.as_deref(), |_| None)
                .unwrap()
        };
        let args = parse(&[]).unwrap();
        assert_eq!(args.backend, Backend::Android);
        assert_eq!(resolve(&args), Path::new("/assets"));

        let check = |backend, binary| {
            let args = parse(&["--backend", backend]).unwrap();
            assert_eq!(resolve(&args), Path::new(binary));
            let args = parse(&[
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
            assert_eq!(resolve(&args), Path::new("/custom/binary"));
            assert_eq!(args.listen, "127.0.0.1:7000".parse::<SocketAddr>().unwrap());
            assert_eq!(args.state_dir, Path::new("/custom/state"));
        };
        check("android", "/assets");
        check("macos", "/assets/CoreADI-26.x86_64");
        check("windows", "/assets/CoreADI.dll");
    }

    #[test]
    fn cli_defaults_and_validation() {
        let mut cmd = Args::command();
        cmd.build();
        let backend_arg = cmd
            .get_arguments()
            .find(|a| a.get_id() == "backend")
            .unwrap();
        assert_eq!(backend_arg.get_default_values()[0], "android");
        assert_eq!(
            backend_arg.get_env().and_then(|v| v.to_str()),
            Some("ANISETTE_BACKEND")
        );
        let listen_default = cmd
            .get_arguments()
            .find(|a| a.get_id() == "listen")
            .unwrap()
            .get_default_values()[0]
            .to_str()
            .unwrap()
            .parse::<SocketAddr>()
            .unwrap();
        assert!(listen_default.ip().is_loopback());
        let state_default = &cmd
            .get_arguments()
            .find(|a| a.get_id() == "state_dir")
            .unwrap()
            .get_default_values()[0];
        assert_eq!(state_default, "data");
        let v3_only_arg = cmd
            .get_arguments()
            .find(|a| a.get_id() == "v3_only")
            .unwrap();
        assert_eq!(v3_only_arg.get_default_values()[0], "false");
        assert_eq!(
            v3_only_arg.get_env().and_then(|v| v.to_str()),
            Some("ANISETTE_V3_ONLY")
        );

        assert!(parse(&["--backend", "android"]).is_ok());
        assert!(parse(&["--backend", "macos"]).is_ok());
        assert!(parse(&["--backend", "windows"]).is_ok());
        assert!(parse(&["--check"]).unwrap().check);
        assert!(!parse(&[]).unwrap().check);
        assert!(parse(&["--v3-only"]).unwrap().v3_only);
        let bare_before_flag = parse(&["--v3-only", "--backend", "macos"]).unwrap();
        assert!(bare_before_flag.v3_only);
        assert_eq!(bare_before_flag.backend, Backend::Macos);
        assert!(parse(&["--v3-only=true"]).unwrap().v3_only);
        assert!(!parse(&["--v3-only=false"]).unwrap().v3_only);
        assert!(parse(&["--v3-only=1"]).unwrap().v3_only);
        assert!(!parse(&["--v3-only=0"]).unwrap().v3_only);
        assert!(parse(&["--v3-only=yes"]).unwrap().v3_only);
        assert!(!parse(&["--v3-only=no"]).unwrap().v3_only);
        assert!(!parse(&[]).unwrap().v3_only);
        assert!(parse(&["--v3-only=maybe"]).is_err());
        assert!(parse(&["--v3-only="]).is_err());
        assert!(parse(&["--backend", "fake"]).is_err());
        assert!(parse(&["--listen", "bad-address", "--state-dir", "data"]).is_err());
    }
}
