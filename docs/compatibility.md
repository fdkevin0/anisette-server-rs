# Compatibility

`anisette-server-rs` exposes the V1 and V3 Anisette endpoints across three Apple ADI backends (`android`, `macos`, and `windows`). Backend names refer to the guest Apple binary executed inside Unicorn, not the host operating system.

| Backend | Pinned guest binary | V1 (`GET /`) | V3 provisioning (`WS /v3/provisioning_session`) | `adi_pb` format |
| --- | --- | --- | --- | --- |
| `android` | Apple Music 4.9.6.1447 (`arm64-v8a` ELF) | Supported (saves Apple routing) | Standard V3 supported (compiled fallback `17106176`) | Raw `adi.pb` bytes |
| `macos` | macOS 26.7.1 (`25G241`) `x86_64` `adid` | Supported (saves Apple routing) | Accepts Apple routing or the experimental fallback `50660608` | `macos-adid` JSON envelope |
| `windows` | iTunes 12.13.12.3, `CoreADI.dll` 4.17.0.0 (`x86_64` PE) | Supported (saves Apple routing) | Standard V3 supported (compiled fallback `84215040`) | `windows-coreadi` JSON envelope |

State snapshots (`adi_pb` and `identity.json`) are backend-specific and cannot be shared across backends. Loaders verify exact SHA-256 hashes from [assets/manifests](../assets/manifests/README.md) before parsing.

## Host support

- **Linux (`x86_64` and `aarch64`) and macOS (`aarch64`)**: Full support for running the server and persisting private V1 state.
- **Windows hosts**: Offline unit tests build and pass, and stateless `--v3-only` mode does not require Unix private state storage. Unix-mode private V1 state storage (`0700`/`0600`) is not implemented on Windows hosts; for stateful V1 on Windows, run the Linux container via Docker Desktop or WSL2.

All three backends execute inside isolated in-memory Unicorn VMs with virtual filesystems and do not access host Apple credentials, system registries, or Wine.

## V3 routing and HTTP profiles

Clients such as AltServer and SideStore append paths to a queryless base URL. Select their backend with `--backend` or a reverse proxy. Other clients may use `?backend=` consistently across requests. See [routing precedence](protocol.md#x-apple-i-md-rinfo-extension-in-v3-finish-messages) and [profile settings](operations.md#runtime-profile-and-header-reference).

| Backend | Compiled HTTP profile | Compatibility notes |
| --- | --- | --- |
| Android | `arm64-v8a`, Android 14 (API 34), `com.apple.android.music/4.9.6`, CFNetwork/978.0.7 with Darwin/18.7.0 | Provisioning and standard V3 routing work, but Apple GrandSlam (`gsa.apple.com`) sign-in currently rejects Android ADI identities (`-80045`, `503`, or `-22410` reported upstream); prefer `macos` (V1 or explicit V3 routing) or `windows` (standard V3) for Apple Account sign-in. If `ANISETTE_ANDROID_CLIENT_INFO` still specifies Windows, unset it and restart with the same state volume to avoid HTTP 401 during provisioning. |
| macOS | `MacBookPro16,2`, `Mac OS X;26.7.1;25G241`, CFNetwork/3860.100.1 with Darwin/25.0.0 | Preserve the literal `Mac OS X` spelling when customizing this profile. The compiled V3 routing fallback is experimental. |
| Windows | Windows PC, `com.apple.iTunes/12.12.4.1`, CFNetwork/808.1.4 | The iTunes profile passed GrandSlam SRP and trusted-device 2FA. The Windows akd profile returned HTML 403. SMS 2FA with Windows client info returned HTTP 403 at `/auth/verify/phone`. |

## Emulator bounds

Each backend implements only the ABI, syscalls, and imported library functions required by its pinned binary; unknown imports fail immediately. Every native Unicorn call is bounded to 5 seconds and 50 million instructions on non-executable stack/heap mappings (`W^X`), and a faulted VM instance is never reused.
