# anisette-server-rs

Anisette V1/V3 server implemented in Rust. It executes pinned Apple ADI binaries (Android, macOS, and Windows) inside Unicorn CPU emulators to generate Anisette headers for clients such as `ipatool`, `AltServer`, and `SideStore` (`omnisette`).

## Quick start (GHCR container)

Published multi-architecture images (`linux/amd64` and `linux/arm64`) are available on GitHub Container Registry and bundle all three backends:

```sh
docker run --rm -p 127.0.0.1:6969:6969 \
  --mount type=volume,src=anisette-android-data,dst=/data \
  ghcr.io/fdkevin0/anisette-server-rs:latest --backend android
```

First startup provisions a device identity with Apple (`https://gsa.apple.com`) and persists it in `/data`. Keep the named volume across restarts to reuse the provisioned identity.

Verify the running server:

```sh
curl -s http://127.0.0.1:6969/
curl -s http://127.0.0.1:6969/v3/client_info
```

### Switching backends

`--backend <android|macos|windows>` sets the container's default backend (`android` by default). You can also override the backend per HTTP/WebSocket request using the `?backend=android|macos|windows` query parameter on a single running container:

```sh
# Use the container's default backend (android)
curl -s http://127.0.0.1:6969/

# Request macOS or Windows headers on the fly via query parameter
curl -s "http://127.0.0.1:6969/?backend=macos"
curl -s "http://127.0.0.1:6969/v3/client_info?backend=windows"
```

Or start a container with a different default `--backend`:

```sh
# macOS adid as default backend
docker run --rm -p 127.0.0.1:6969:6969 \
  --mount type=volume,src=anisette-macos-data,dst=/data \
  ghcr.io/fdkevin0/anisette-server-rs:latest --backend macos
```

All three backends support V1 (`GET /`). Non-default V1 backends initialize on their first V1 request and store their state under `/data/<backend>/identity.json`. For V3 clients that append paths to a queryless base URL, select the backend with `--backend`. Android and Windows support standard V3 finish messages. macOS also accepts them using an experimental routing fallback. See [Compatibility](docs/compatibility.md).

## Runtime configuration

Omit any profile setting to use its compiled default. The server validates all three profiles at startup, including backends selected later via `?backend=`. A backend's client info and user agent apply to V1 headers, `/v3/client_info`, and the server's Apple provisioning requests.

| Backend | Client info variable | User agent variable | V3 fallback variable and default |
| --- | --- | --- | --- |
| Android | `ANISETTE_ANDROID_CLIENT_INFO` | `ANISETTE_ANDROID_USER_AGENT` | `ANISETTE_ANDROID_V3_ROUTING` = `17106176` |
| macOS | `ANISETTE_MACOS_CLIENT_INFO` | `ANISETTE_MACOS_USER_AGENT` | `ANISETTE_MACOS_V3_ROUTING` = `50660608` (experimental) |
| Windows | `ANISETTE_WINDOWS_CLIENT_INFO` | `ANISETTE_WINDOWS_USER_AGENT` | `ANISETTE_WINDOWS_V3_ROUTING` = `84215040` |

The common V1 defaults are `ANISETTE_SERIAL_NUMBER=0` for a new identity, `ANISETTE_TIMEZONE=UTC`, `ANISETTE_LOCALE=en_US`, and `ANISETTE_CLIENT_APP_NAME=Setup`. A restored V1 identity keeps its saved serial unless you set `ANISETTE_SERIAL_NUMBER` explicitly. Serial and app name also apply to Apple provisioning requests. The compiled macOS client info uses `Mac OS X`. Exact profile strings and input limits are in the [runtime configuration reference](docs/operations.md#runtime-profile-and-header-reference).

V3 uses routing supplied by the client first, then non-zero native ADI routing, then the configured fallback, then the compiled fallback. An existing V3 identity can retain its saved routing. To test a different fallback, a client may need a new provisioning session.

### Docker Compose

This `compose.yaml` uses the macOS volume from the example above. Keep a separate volume for each default backend because device identities are backend-specific.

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
      ANISETTE_LOCALE: "en_US"
      ANISETTE_TIMEZONE: "UTC"
volumes:
  device:
    name: anisette-macos-data
```

Run `docker compose up -d` after editing the environment. Compose recreates the container with the new values and reuses the image and named volume.

## API endpoints

All four endpoints accept an optional `?backend=android|macos|windows` query parameter (defaulting to the server's `--backend` startup flag):

| Endpoint | Method | Description |
| --- | --- | --- |
| `/` | `GET` | Returns Anisette V1 headers (`X-Apple-I-MD`, `X-Apple-I-MD-M`, `X-MMe-Client-Info`, etc.) using the server's persisted identity |
| `/v3/client_info` | `GET`, `HEAD` | Returns `client_info` and `user_agent` strings for V3 clients |
| `/v3/get_headers` | `POST` | Generates V3 OTP headers from client-supplied Base64 `identifier` and `adi_pb` |
| `/v3/provisioning_session` | `GET` (WebSocket) | Interactive V3 device provisioning session |

## Documentation

| Topic | Guide |
| --- | --- |
| Docker deployment, CLI flags, proxies, and state storage | [Running and deployment](docs/operations.md) |
| Backend comparison, V3 routing differences, and host support | [Compatibility](docs/compatibility.md) |
| V1/V3 wire format, validation rules, and resource budgets | [Protocol reference](docs/protocol.md) |
| Preparing Apple ADI binaries for non-Docker local builds | [Asset preparation](assets/README.md) |
| Building, offline test suite, and live backend verification | [Development and validation](docs/development.md) |
| Upstream references and license inventory | [Provenance](docs/upstream.md), [Third-party notices](THIRD_PARTY_NOTICES.md), [Dependency licenses](docs/licenses.md) |
| Contributing, code of conduct, and security policy | [Contributing](CONTRIBUTING.md), [Code of conduct](CODE_OF_CONDUCT.md), [Security policy](SECURITY.md) |

## Acknowledgements

This project builds upon the protocol specifications, reverse-engineering research, and emulator models from the following projects:

- **[Dadoum/anisette-v3-server](https://github.com/Dadoum/anisette-v3-server)** — Reference Anisette V1 and V3 HTTP/WebSocket protocol contract.
- **[SideStore/apple-private-apis](https://github.com/SideStore/apple-private-apis)** — `omnisette` V3 client behavior and opaque `adi_pb` state persistence reference.
- **[malmeloo/Anisette.py](https://github.com/malmeloo/Anisette.py)** — Android ARM64 Unicorn VM layout, symbol hooks, and RemoteADI client reference.
- **[sacca97/os-findmy-e](https://github.com/sacca97/os-findmy-e)** — macOS `adid` Mach-O loader, CoreADI dispatcher framing, guest heap allocator, and CoreFoundation/XPC stub models.
