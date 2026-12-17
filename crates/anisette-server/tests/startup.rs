use std::{
    ffi::OsStr,
    process::{Command, Output},
};

fn run_server<K, V, A>(
    envs: impl IntoIterator<Item = (K, V)>,
    args: impl IntoIterator<Item = A>,
) -> Output
where
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
    A: AsRef<OsStr>,
{
    Command::new(env!("CARGO_BIN_EXE_anisette-server"))
        .env_clear()
        .envs(envs)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn invalid_environment_fails_before_backend_or_state_access() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let missing = root.path().join("missing");
    let result = run_server(
        [("ANISETTE_WINDOWS_CLIENT_INFO", "private\r\nInjected: yes")],
        [
            OsStr::new("--binary"),
            missing.as_os_str(),
            OsStr::new("--state-dir"),
            state.as_os_str(),
        ],
    );
    assert!(!result.status.success());
    let error = String::from_utf8(result.stderr).unwrap();
    assert_eq!(
        error.trim(),
        "ANISETTE_WINDOWS_CLIENT_INFO must contain 1 to 512 printable ASCII bytes"
    );
    assert!(!state.exists());
}

#[test]
fn invalid_listen_env_is_rejected_without_touching_state() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let result = run_server(
        [
            ("ANISETTE_LISTEN", OsStr::new("not-a-socket")),
            ("ANISETTE_STATE_DIR", state.as_os_str()),
        ],
        std::iter::empty::<&OsStr>(),
    );
    assert!(!result.status.success());
    assert!(!state.exists());
}

#[test]
fn v3_only_env_is_accepted_without_touching_state() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let missing = root.path().join("missing");
    let result = run_server(
        [("ANISETTE_V3_ONLY", "true")],
        [
            OsStr::new("--binary"),
            missing.as_os_str(),
            OsStr::new("--state-dir"),
            state.as_os_str(),
        ],
    );
    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(
        stderr.contains("could not read ADI binary"),
        "expected missing binary error, got: {stderr}"
    );
    assert!(!state.exists());
}

#[test]
fn invalid_v3_only_env_is_rejected_without_touching_state() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let missing = root.path().join("missing");
    let result = run_server(
        [("ANISETTE_V3_ONLY", "maybe")],
        [
            OsStr::new("--binary"),
            missing.as_os_str(),
            OsStr::new("--state-dir"),
            state.as_os_str(),
        ],
    );
    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(
        stderr.contains("--v3-only"),
        "expected --v3-only validation error, got: {stderr}"
    );
    assert!(!state.exists());
}

#[test]
fn backend_env_selects_windows_backend_without_touching_state() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let fake_binary = root.path().join("CoreADI.dll");
    std::fs::write(&fake_binary, b"not a valid windows binary").unwrap();
    let result = run_server(
        [("ANISETTE_BACKEND", "windows")],
        [
            OsStr::new("--binary"),
            fake_binary.as_os_str(),
            OsStr::new("--state-dir"),
            state.as_os_str(),
        ],
    );
    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert_eq!(stderr.trim(), "unrecognized Windows binary");
    assert!(!state.exists());
}

#[test]
fn invalid_backend_env_is_rejected_without_touching_state() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let result = run_server(
        [("ANISETTE_BACKEND", "ios")],
        [OsStr::new("--state-dir"), state.as_os_str()],
    );
    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(
        stderr.contains("--backend"),
        "expected --backend validation error, got: {stderr}"
    );
    assert!(!state.exists());
}

#[test]
fn v3_only_cli_false_overrides_env() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let missing = root.path().join("missing");
    // Invalid env value proves CLI `--v3-only=false` takes precedence over `ANISETTE_V3_ONLY`.
    let result = run_server(
        [("ANISETTE_V3_ONLY", "invalid")],
        [
            OsStr::new("--v3-only=false"),
            OsStr::new("--binary"),
            missing.as_os_str(),
            OsStr::new("--state-dir"),
            state.as_os_str(),
        ],
    );
    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(
        stderr.contains("could not read ADI binary"),
        "expected missing binary error, got: {stderr}"
    );
    assert!(!state.exists());
}

#[test]
fn v3_only_env_accepts_boolish_digits_and_rejects_empty() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let missing = root.path().join("missing");
    let args = [
        OsStr::new("--binary"),
        missing.as_os_str(),
        OsStr::new("--state-dir"),
        state.as_os_str(),
    ];

    let one = run_server([("ANISETTE_V3_ONLY", "1")], args);
    assert!(!one.status.success());
    let stderr = String::from_utf8(one.stderr).unwrap();
    assert!(
        stderr.contains("could not read ADI binary"),
        "expected missing binary error for ANISETTE_V3_ONLY=1, got: {stderr}"
    );

    let zero = run_server([("ANISETTE_V3_ONLY", "0")], args);
    assert!(!zero.status.success());
    let stderr = String::from_utf8(zero.stderr).unwrap();
    assert!(
        stderr.contains("could not read ADI binary"),
        "expected missing binary error for ANISETTE_V3_ONLY=0, got: {stderr}"
    );

    let empty = run_server([("ANISETTE_V3_ONLY", "")], args);
    assert!(!empty.status.success());
    let stderr = String::from_utf8(empty.stderr).unwrap();
    assert!(
        stderr.contains("--v3-only"),
        "expected --v3-only validation error for empty value, got: {stderr}"
    );
    assert!(!state.exists());
}

#[test]
fn check_ignores_unrelated_runtime_config_and_validates_selected_binary_env() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let fake_binary = root.path().join("CoreADI.dll");
    std::fs::write(&fake_binary, b"not a valid windows binary").unwrap();
    let check_args = [
        OsStr::new("--backend"),
        OsStr::new("windows"),
        OsStr::new("--check"),
        OsStr::new("--state-dir"),
        state.as_os_str(),
    ];

    let checked = run_server(
        [
            ("ANISETTE_WINDOWS_V3_ROUTING", OsStr::new("bad")),
            ("ANISETTE_WINDOWS_BINARY", fake_binary.as_os_str()),
        ],
        check_args,
    );
    assert!(!checked.status.success());
    assert_eq!(
        String::from_utf8(checked.stderr).unwrap().trim(),
        "unrecognized Windows binary"
    );

    let empty_env = run_server(
        [
            ("ANISETTE_WINDOWS_V3_ROUTING", OsStr::new("bad")),
            ("ANISETTE_WINDOWS_BINARY", OsStr::new("")),
        ],
        check_args,
    );
    assert!(!empty_env.status.success());
    assert_eq!(
        String::from_utf8(empty_env.stderr).unwrap().trim(),
        "ANISETTE_WINDOWS_BINARY must not be empty"
    );
    assert!(!state.exists());
}

#[test]
fn windows_binary_env_selects_windows_binary_path() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let fake_binary = root.path().join("CoreADI.dll");
    std::fs::write(&fake_binary, b"not a valid windows binary").unwrap();

    let result = run_server(
        [
            ("ANISETTE_BACKEND", OsStr::new("windows")),
            ("ANISETTE_WINDOWS_BINARY", fake_binary.as_os_str()),
        ],
        [OsStr::new("--state-dir"), state.as_os_str()],
    );
    assert!(!result.status.success());
    assert_eq!(
        String::from_utf8(result.stderr).unwrap().trim(),
        "unrecognized Windows binary"
    );
    assert!(!state.exists());
}
