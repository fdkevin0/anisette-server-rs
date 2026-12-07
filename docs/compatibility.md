# Compatibility

`anisette-server-rs` exposes the V1 and V3 Anisette endpoints across three Apple ADI backends (`android`, `macos`, and `windows`). Backend names refer to the guest Apple binary executed inside Unicorn, not the host operating system.

| Backend | Pinned guest binary | V1 (`GET /`) | V3 provisioning (`WS /v3/provisioning_session`) | `adi_pb` format |
| --- | --- | --- | --- | --- |
| `android` | Apple Music 4.9.6.1447 (`arm64-v8a` ELF) | Supported (saves Apple routing) | Standard V3 supported (compiled fallback `17106176`) | Raw `adi.pb` bytes |
| `macos` | macOS 26.7.1 (`25G241`) `x86_64` `adid` | Supported (saves Apple routing) | Accepts Apple routing or an experimental (compiled fallback `50660608`) | `macos-adid` JSON envelope |
| `windows` | iTunes 12.13.12.3, `CoreADI.dll` 4.17.0.0 (`x86_64` PE) | Supported (saves Apple routing) | Standard V3 supported (compiled fallback `84215040`) | `windows-coreadi` JSON envelope |

State snapshots (`adi_pb` and `identity.json`) are backend-specific and cannot be shared across backends. Loaders verify exact SHA-256 hashes from [assets/manifests](../assets/manifests/README.md) before parsing.

## Host support

- **Linux (`x86_64` and `aarch64`) and macOS (`aarch64`)**: Full support for running the server and persisting private V1 state.
- **Windows hosts**: Offline unit tests build and pass, but Unix-mode private state storage (`0700`/`0600`) is not implemented on Windows hosts; run the Linux container via Docker Desktop or WSL2 on Windows.

All three backends execute inside isolated in-memory Unicorn VMs with virtual filesystems and do not access host Apple credentials, system registries, or Wine.

## V3 routing and HTTP profiles

Standard V3 clients send `ptm` and `tk` at finish. Extended clients can also forward Apple's `X-Apple-I-MD-RINFO`. The forwarded value takes precedence over non-zero native ADI routing. When both are absent, the server uses the configured backend fallback, then its compiled fallback. If all sources are absent, provisioning fails. A V3 identity can retain routing in its saved `adi_pb`. Start a new provisioning session to exercise a changed fallback when the existing identity already has routing.

AltServer, SideStore and other `omnisette` clients append paths to a queryless base URL. Choose their backend with `--backend` or a reverse proxy. Clients that construct each request can use `?backend=` consistently across V3 routes. V1 performs its own HTTPS exchange with Apple and persists Apple's routing.

| Backend | Compiled HTTP profile | Compatibility notes |
| --- | --- | --- |
| Android | Windows PC, `com.apple.akd/1.0`, CFNetwork/978.0.7 with Darwin/18.7.0 | The guest remains Android. Previous GSA testing with a Mac client profile returned `-80045`. |
| macOS | `MacBookPro16,2`, `Mac OS X;26.7.1;25G241`, CFNetwork/3860.100.1 with Darwin/25.0.0 | Preserve the literal `Mac OS X` spelling when customizing this profile. The compiled V3 routing fallback is experimental. |
| Windows | Windows PC, `com.apple.iTunes/12.12.4.1`, CFNetwork/808.1.4 | The iTunes profile is the default for GrandSlam. Previous tests with the Windows akd profile returned HTML 403. SMS 2FA with Windows client info returned HTTP 403 at `/auth/verify/phone`. |

For a selected backend, V1, V3 client info, and server-side provisioning share one profile. On their next save, existing V1 records receive the effective client info and user agent. They keep their saved serial unless `ANISETTE_SERIAL_NUMBER` supplies an explicit replacement. Their device identifiers and ADI state survive configuration changes. OTPs and client timestamps are generated at request time.

### Docker Compose profile selection

This `compose.override.yaml` for the [README Compose service](../README.md#docker-compose) shows all optional settings at their compiled defaults. Keep only the entries you want to pin. Every backend can be configured in the same container, including those initialized later by a V1 query.

```yaml
services:
  anisette:
    environment:
      ANISETTE_ANDROID_CLIENT_INFO: "<PC> <Windows;6.2(0,0);9200> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
      ANISETTE_ANDROID_USER_AGENT: "akd/1.0 CFNetwork/978.0.7 Darwin/18.7.0"
      ANISETTE_ANDROID_V3_ROUTING: "17106176"
      ANISETTE_MACOS_CLIENT_INFO: "<MacBookPro16,2> <Mac OS X;26.7.1;25G241> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
      ANISETTE_MACOS_USER_AGENT: "akd/1.0 CFNetwork/3860.100.1 Darwin/25.0.0"
      ANISETTE_MACOS_V3_ROUTING: "50660608"
      ANISETTE_WINDOWS_CLIENT_INFO: "<PC> <Windows;6.2(0,0);9200> <com.apple.AuthKit/1 (com.apple.iTunes/12.12.4.1)>"
      ANISETTE_WINDOWS_USER_AGENT: "akd/1.0 CFNetwork/808.1.4"
      ANISETTE_WINDOWS_V3_ROUTING: "84215040"
      ANISETTE_SERIAL_NUMBER: "0"
      ANISETTE_TIMEZONE: "UTC"
      ANISETTE_LOCALE: "en_US"
      ANISETTE_CLIENT_APP_NAME: "Setup"
```

Apply changes with `docker compose up -d`. Routing accepts positive decimal u64 values. Header values accept 1–512 printable ASCII bytes, except for the serial's 64-byte limit. See the [runtime reference](operations.md#runtime-profile-and-header-reference).

## Emulator bounds

Each backend implements only the ABI, syscalls, and imported library functions required by its pinned binary; unknown imports fail immediately. Every native Unicorn call is bounded to 5 seconds and 50 million instructions on non-executable stack/heap mappings (`W^X`), and a faulted VM instance is never reused.
