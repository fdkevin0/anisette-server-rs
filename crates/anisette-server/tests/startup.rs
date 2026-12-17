use std::process::Command;

#[test]
fn invalid_environment_fails_before_backend_or_state_access() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let result = Command::new(env!("CARGO_BIN_EXE_anisette-server"))
        .env_clear()
        .env("ANISETTE_WINDOWS_CLIENT_INFO", "private\r\nInjected: yes")
        .arg("--binary")
        .arg(root.path().join("missing"))
        .arg("--state-dir")
        .arg(&state)
        .output()
        .unwrap();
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
    let result = Command::new(env!("CARGO_BIN_EXE_anisette-server"))
        .env_clear()
        .env("ANISETTE_LISTEN", "not-a-socket")
        .env("ANISETTE_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!state.exists());
}
