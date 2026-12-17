# Running and deployment

Start with the [README quick start](../README.md#quick-start-ghcr-container), or see the configuration details below. For backend selection and client compatibility, see [Compatibility](compatibility.md).

## Docker (GHCR)

CI publishes multi-architecture images (`linux/amd64` and `linux/arm64`) to GitHub Container Registry (`ghcr.io/fdkevin0/anisette-server-rs`). Both `:latest` and `:main` track successful `main` branch builds; version tags such as `:0.1.0` pin releases. Each image bundles all three verified Apple ADI backends (`android`, `macos`, and `windows`).

```sh
docker volume create anisette-macos-data
docker run --rm --name anisette-macos -p 127.0.0.1:6969:6969 \
  --mount type=volume,src=anisette-macos-data,dst=/data \
  ghcr.io/fdkevin0/anisette-server-rs:latest --backend macos
```

Use `--backend android`, `--backend macos`, or `--backend windows` (or `ANISETTE_BACKEND`) to set the default backend at startup, or pass `?backend=android|macos|windows` on individual API requests. Each V1 backend stores its state at `/data/<backend>/identity.json` (initialized lazily on first request for non-default backends), with automatic fallback to a legacy root `/data/identity.json` when its recorded `backend` matches. Do not share a state volume across concurrent container instances.

## Running locally

Rust 1.100.1 is pinned via `rust-toolchain.toml`. Install CMake, Ninja (`ninja-build`), a C/C++ compiler, and `libclang`, then [prepare the Apple binaries](../assets/README.md).

Ensure the parent directory of `--state-dir` exists before starting the server (for `--state-dir ./data`, `.` already exists):

```sh
cargo run --release -p anisette-server -- --backend android \
  --binary ./assets/local/android-4.9.6 --state-dir ./data
```

For macOS ADI, pass `--backend macos --binary ./assets/local/CoreADI-26.x86_64`; for Windows ADI, pass `--backend windows --binary ./assets/local/CoreADI.dll`. To enable multi-backend `?backend=` switching outside Docker, set `ANISETTE_ANDROID_LIBS`, `ANISETTE_MACOS_BINARY`, and `ANISETTE_WINDOWS_BINARY`. Private V1 state storage requires a Unix host (`0700` directory and `0600` file permissions); `--v3-only` does not access state storage.

## Configuration

| Setting | CLI / environment | Local default | Docker default |
| --- | --- | --- | --- |
| Backend | `--backend` / `ANISETTE_BACKEND` | `android` | `android` |
| Listener | `--listen` / `ANISETTE_LISTEN` | `127.0.0.1:6969` | `0.0.0.0:6969` |
| State directory | `--state-dir` / `ANISETTE_STATE_DIR` | `data` | `/data` |
| V3-only mode | `--v3-only[=<bool>]` / `ANISETTE_V3_ONLY` | `false` | `false` |
| Binary override (startup backend) | `--binary` | Selected backend env var or compiled path | Selected backend env var or compiled path |
| Android binary path | `ANISETTE_ANDROID_LIBS` | `/assets` | `/assets` |
| macOS binary path | `ANISETTE_MACOS_BINARY` | `/assets/CoreADI-26.x86_64` | `/assets/CoreADI-26.x86_64` |
| Windows binary path | `ANISETTE_WINDOWS_BINARY` | `/assets/CoreADI.dll` | `/assets/CoreADI.dll` |
| Offline binary check | `--check` | `false` | `false` |

CLI arguments override environment variables. `--binary` overrides only the startup `--backend`; per-backend paths from `ANISETTE_ANDROID_LIBS`, `ANISETTE_MACOS_BINARY`, and `ANISETTE_WINDOWS_BINARY` apply to both startup and lazy `?backend=` loading. `--v3-only` and `ANISETTE_V3_ONLY` accept boolish values (`true`/`false`, `1`/`0`, `yes`/`no`, `on`/`off`), and `--v3-only=false` overrides `ANISETTE_V3_ONLY=true`. Empty environment variable values (`""`) fail closed rather than falling back to defaults. Bare `PORT` is ignored; set `ANISETTE_LISTEN=0.0.0.0:<port>` (or `--listen`) explicitly.

Keep the published host port bound to `127.0.0.1` for local use. Public deployments should run behind a reverse proxy with TLS and access control.

### Runtime profile and header reference

Each variable is optional. The server reads these values once, before opening backend binaries, touching device state, or binding a listener. An invalid value on any backend fails startup and the error names the variable. All header values accept printable ASCII (space through `~`), with at least one byte. Tabs, CR, LF, DEL, and non-ASCII bytes are rejected.

| Environment variable | Used for | Compiled default | Limit |
| --- | --- | --- | --- |
| `ANISETTE_ANDROID_CLIENT_INFO` | Android client info | `<arm64-v8a><Android; 14; 34><com.apple.AuthKit/1 (com.apple.android.music/4.9.6)>` | 512 bytes |
| `ANISETTE_ANDROID_USER_AGENT` | Android user agent | `akd/1.0 CFNetwork/978.0.7 Darwin/18.7.0` | 512 bytes |
| `ANISETTE_ANDROID_V3_ROUTING` | Android V3 fallback | `17106176` (`0x01050500`) | Positive decimal u64 |
| `ANISETTE_MACOS_CLIENT_INFO` | macOS client info | `<MacBookPro16,2> <Mac OS X;26.7.1;25G241> <com.apple.AuthKit/1 (com.apple.akd/1.0)>` | 512 bytes |
| `ANISETTE_MACOS_USER_AGENT` | macOS user agent | `akd/1.0 CFNetwork/3860.100.1 Darwin/25.0.0` | 512 bytes |
| `ANISETTE_MACOS_V3_ROUTING` | Experimental macOS V3 fallback | `50660608` (`0x03050500`) | Positive decimal u64 |
| `ANISETTE_WINDOWS_CLIENT_INFO` | Windows client info | `<PC> <Windows;6.2(0,0);9200> <com.apple.AuthKit/1 (com.apple.iTunes/12.12.4.1)>` | 512 bytes |
| `ANISETTE_WINDOWS_USER_AGENT` | Windows user agent | `akd/1.0 CFNetwork/808.1.4` | 512 bytes |
| `ANISETTE_WINDOWS_V3_ROUTING` | Windows V3 fallback | `84215040` (`0x05050500`) | Positive decimal u64 |
| `ANISETTE_SERIAL_NUMBER` | `X-Apple-I-SRL-NO` in V1 and Apple provisioning | Saved serial on restore, `0` for a new identity | 64 bytes |
| `ANISETTE_TIMEZONE` | `X-Apple-I-TimeZone` in V1 | `UTC` | 512 bytes |
| `ANISETTE_LOCALE` | `X-Apple-Locale` in V1 | `en_US` | 512 bytes |
| `ANISETTE_CLIENT_APP_NAME` | `X-Apple-Client-App-Name` in V1 and Apple provisioning | `Setup` | 512 bytes |

Use decimal digits in routing variables, from `1` through `18446744073709551615`. The hex equivalents in the table identify the constants. Empty values, signs, whitespace, hex literals and overflow fail startup. Omit a routing variable entirely to select its compiled fallback.

V1, `/v3/client_info` and server-side Apple provisioning use the same profile. V1 uses Apple's routing. See [V3 routing precedence](protocol.md#x-apple-i-md-rinfo-extension-in-v3-finish-messages). A profile query neither loads the selected binary nor starts a V1 worker.

### Stateless V3-only mode and Render deployment

Pass `--v3-only` (or set `ANISETTE_V3_ONLY=true` / `1`; pass `--v3-only=false` to override the environment variable) to run without V1 state:

- All requests to `/` return `404 Not Found`.
- Startup skips opening `--state-dir` and does not contact Apple for V1 device provisioning, while `/v3/client_info`, `/v3/get_headers`, and `/v3/provisioning_session` remain available for all backends.
- Suitable for ephemeral or stateless container hosts and public V3 test instances (still place public deployments behind a reverse proxy with rate limiting or access control).

The repository includes a [Render Blueprint](../render.yaml) that deploys `ghcr.io/fdkevin0/anisette-server-rs:latest` on Render's Free plan with `ANISETTE_BACKEND=windows`, `ANISETTE_LISTEN=0.0.0.0:10000`, `ANISETTE_V3_ONLY=true`, and `/v3/client_info` as the health check path (`windows` is selected by default so queryless V3 clients avoid Android GrandSlam sign-in rejections while keeping non-experimental V3 fallback routing; callers can still select `?backend=android` or `?backend=macos` per request). Because image-backed Render services do not auto-redeploy on registry pushes, you can optionally configure a `RENDER_DEPLOY_HOOK` repository secret so the `publish` job in `.github/workflows/ci.yml` triggers a redeploy after publishing a new `main` image.

### Docker Compose

To update a running macOS service, keep its existing volume name, change only the settings you want to pin, and run `docker compose up -d`. Restart native processes after changing the environment.

```yaml
services:
  anisette:
    image: ghcr.io/fdkevin0/anisette-server-rs:latest
    ports: ["127.0.0.1:6969:6969"]
    volumes: ["device:/data"]
    environment:
      ANISETTE_BACKEND: "macos"
      ANISETTE_MACOS_V3_ROUTING: "50660608"
      ANISETTE_LOCALE: "fr_FR"
volumes:
  device:
    name: anisette-macos-data
```

## Device state and restart

On startup (and on V1 requests if not yet provisioned), the server provisions an identity with Apple and atomically writes `<state_dir>/<backend>/identity.json` before serving V1 headers. When `<state_dir>/<backend>/identity.json` does not exist yet, a legacy root `<state_dir>/identity.json` is reused automatically if its recorded `backend` matches, while other backends use `<state_dir>/<backend>/identity.json`. Subsequent restarts restore the saved identity without contacting Apple; generating OTPs for a provisioned device requires no network access. Corrupted or mismatched state files fail startup rather than silently resetting the device identity.

Changing the profile preserves device IDs and ADI state. Omit `ANISETTE_SERIAL_NUMBER` to retain the saved serial. When restoring an already-provisioned V1 identity, an explicit `ANISETTE_SERIAL_NUMBER` replacement takes effect immediately and persists to `identity.json` on the next V1 request (and is retained even if you later remove the variable). Set it to `"0"` only to reset the serial.

The Docker container runs as UID/GID `10001`. Named Docker volumes automatically inherit `/data` ownership (`10001:10001`, mode `0700`); host bind mounts must be owned by UID `10001` with mode `0700`.

### Storage and shutdown invariants

- The parent directory of `--state-dir` must already exist.
- State directories enforce mode `0700` and state files enforce mode `0600`; wrong ownership, symlinks, and multiple hard links are rejected.
- An exclusive lock (`identity.lock`) prevents concurrent processes from sharing a state directory.
- State records validate `version`, `backend`, `identifier`, `adi_pb`, and full header metadata (`device_id`, 64-hex `local_user_id`, `serial`, `client_info`, and `user_agent`).
- Saves write to a temporary file, `fsync`, rename atomically, and `fsync` the directory.
- `SIGINT`/`SIGTERM` stops accepting new requests, closes active WebSockets, waits for in-flight execution and state saves to complete, and releases `identity.lock`.

## Proxies and offline checks

Provisioning respects `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` (and lowercase variants). When running in Docker, forward proxy variables explicitly (`docker run -e HTTPS_PROXY -e NO_PROXY ...`) and ensure the proxy address is reachable from inside the container namespace.

To verify bundled binary loading without network access, state initialization, or validating unrelated runtime profile/routing variables:

```sh
docker run --rm --network none ghcr.io/fdkevin0/anisette-server-rs:latest --backend android --check
```

Repeat with `--backend macos` or `--backend windows`.

### Provisioning TLS settings

The server looks up endpoints at `gsa.apple.com` and accepts only `gsa.apple.com` and `gsd.apple.com` (Android) over HTTPS on port 443. `reqwest` uses `rustls` with system and [bundled Apple roots](upstream.md#platform-and-tls-references). Redirects are disabled. Requests have a 10-second connect timeout, 20-second total timeout and 1 MiB response limit.

## Local image builds

```sh
docker build -t anisette-server-rs:local .
```

The multi-stage Dockerfile downloads and verifies all three pinned backends by SHA-256 during build and copies only the verified libraries and compiled server binary into the runtime image. If an upstream download URL (such as the unversioned Android `applemusic.apk` endpoint) serves a changed file, `docker build` fails closed at the verification step while pre-built GHCR images continue to work normally. See [Asset preparation](../assets/README.md) for upstream download URLs and hashes.
