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

Use `--backend android`, `--backend macos`, or `--backend windows` to set the default backend at startup, or pass `?backend=android|macos|windows` on individual API requests. The default backend stores its V1 state at `/data/identity.json`, while any non-default V1 backend requested via `?backend=` is initialized lazily on first request under `/data/<backend>/identity.json`. Do not share a state volume across concurrent container instances.

## Running locally

Rust 1.100.0 is pinned via `rust-toolchain.toml`. Install CMake, Ninja (`ninja-build`), a C/C++ compiler, and `libclang`, then [prepare the Apple binaries](../assets/README.md).

Ensure the parent directory of `--state-dir` exists before starting the server (for `--state-dir ./data`, `.` already exists):

```sh
cargo run --release -p anisette-server -- --backend android \
  --binary ./assets/local/android-4.9.6 --state-dir ./data
```

For macOS ADI, pass `--backend macos --binary ./assets/local/CoreADI-26.x86_64`; for Windows ADI, pass `--backend windows --binary ./assets/local/CoreADI.dll`. Private state storage requires a Unix host (`0700` directory and `0600` file permissions).

## Configuration

| Setting | CLI / environment | Local default | Docker default |
| --- | --- | --- | --- |
| Backend | `--backend` | `android` | `android` |
| Listener | `--listen` / `ANISETTE_LISTEN` | `127.0.0.1:6969` | `0.0.0.0:6969` |
| State directory | `--state-dir` / `ANISETTE_STATE_DIR` | `data` | `/data` |
| Binary override | `--binary` | Backend path below | Backend path below |

CLI arguments override environment variables. `--binary` overrides the binary path for the startup `--backend`; default binary paths (also used when loading non-default backends via `?backend=`) are `/assets` for Android, `/assets/CoreADI-26.x86_64` for macOS, and `/assets/CoreADI.dll` for Windows.

Keep the published host port bound to `127.0.0.1` for local use. Public deployments should run behind a reverse proxy with TLS and access control.

### Runtime profile and header reference

Each variable is optional. The server reads these values once, before opening backend binaries, touching device state, or binding a listener. An invalid value on any backend fails startup and the error names the variable. All header values accept printable ASCII (space through `~`), with at least one byte. Tabs, CR, LF, DEL, and non-ASCII bytes are rejected.

| Environment variable | Used for | Compiled default | Limit |
| --- | --- | --- | --- |
| `ANISETTE_ANDROID_CLIENT_INFO` | Android client info | `<PC> <Windows;6.2(0,0);9200> <com.apple.AuthKit/1 (com.apple.akd/1.0)>` | 512 bytes |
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

The request's selected backend supplies the profile for `/v3/client_info`, V1 headers and the server-side Apple exchange. V1 uses routing returned by Apple. V3 uses client-supplied routing, non-zero native ADI routing, the configured backend fallback, then the compiled fallback, in that order. Missing routing after those steps is an error. A provisioned V3 identity can retain its routing in `adi_pb`, so testing a fallback change may require a new provisioning session.

### Docker Compose example

This service selects macOS as the default. Keep the existing identity volume when applying changes. To reuse an existing deployment, set `device.name` to its actual Docker volume name.

```yaml
services:
  anisette:
    image: ghcr.io/fdkevin0/anisette-server-rs:latest
    command: ["--backend", "macos"]
    ports:
      - "127.0.0.1:6969:6969"
    volumes:
      - device:/data
    environment:
      ANISETTE_MACOS_CLIENT_INFO: "<MacBookPro16,2> <Mac OS X;26.7.1;25G241> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
      ANISETTE_MACOS_USER_AGENT: "akd/1.0 CFNetwork/3860.100.1 Darwin/25.0.0"
      ANISETTE_MACOS_V3_ROUTING: "50660608"
      ANISETTE_CLIENT_APP_NAME: "Setup"
volumes:
  device:
    name: anisette-macos-data
```

Run `docker compose up -d` after changing the environment. Compose applies the values by recreating the container from the same image. For a native process, restart it with the updated environment.

## Device state and restart

On startup (and on V1 requests if not yet provisioned), the server provisions an identity with Apple and atomically writes `identity.json` before serving V1 headers. Subsequent restarts restore the saved identity without contacting Apple; generating OTPs for a provisioned device requires no network access. Corrupted or mismatched state files fail startup rather than silently resetting the device identity.

On restore, the V1 worker keeps the saved device ID, local user ID, identifier and ADI state. It refreshes the client info and user agent and applies any explicit serial override on the next normal atomic save. Removing `ANISETTE_SERIAL_NUMBER` after that save keeps the last saved serial. Set it to `"0"` to reset the serial explicitly. V1 responses and Apple provisioning use the same effective serial. Timezone, locale and app name come from the startup configuration. A profile lookup for a non-default backend leaves its V1 worker and disk state untouched.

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

To verify bundled binary loading without network access or state initialization:

```sh
docker run --rm --network none ghcr.io/fdkevin0/anisette-server-rs:latest --backend android --check
```

Repeat with `--backend macos` or `--backend windows`.

### Provisioning TLS settings

Provisioning uses `reqwest` with `rustls`, platform root certificates, and the bundled Apple Inc. Root CA (`crates/anisette/apple-root-ca.pem`). Redirects are disabled, provisioning URLs are restricted to `https://gsa.apple.com`, and requests enforce a 10-second connect timeout, 20-second total timeout, and 1 MiB response body limit.

## Local image builds

```sh
docker build -t anisette-server-rs:local .
```

The multi-stage Dockerfile downloads and verifies all three pinned backends by SHA-256 during build and copies only the verified libraries and compiled server binary into the runtime image. If an upstream download URL (such as the unversioned Android `applemusic.apk` endpoint) serves a changed file, `docker build` fails closed at the verification step while pre-built GHCR images continue to work normally. See [Asset preparation](../assets/README.md) for upstream download URLs and hashes.
