# Development and validation

Use this guide to build, lint, test, and verify the workspace. For local prerequisites and binary preparation, see [Running locally](operations.md#running-locally) and [Asset preparation](../assets/README.md).

## Prerequisites

- Rust `1.100.0` (pinned in `rust-toolchain.toml`)
- CMake, Ninja (`ninja-build`), a C/C++ compiler, and `libclang` (required to compile `unicorn-engine-sys`)
- `7z` (`p7zip-full`) when extracting the Windows `CoreADI.dll` from the iTunes installer locally

## Offline checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-targets --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked
```

Offline tests run without Apple binaries or external network access. They require a host environment that allows Unicorn JIT mappings and loopback sockets.

The offline suite covers:
- Base64/JSON protocol parsing, bounds, and error redaction
- Provisioning session state machine ordering and cancellation
- HTTP method routing (`GET /`, `GET, HEAD /v3/client_info`, `POST /v3/get_headers`), body timeouts, and WebSocket `Origin` rejection
- WebSocket handshake timeouts, disconnection, and graceful shutdown
- Private state directory permissions (`0700`/`0600`), flock exclusion, and atomic saves
- ELF, Mach-O, and PE loader bounds and segment overlap checks
- Guest heap allocation, W^X memory protection, TLS slot reuse, and instruction/time limits

## Real-backend validation

With all three pinned Apple binaries prepared locally, run the full live test suite against Apple's provisioning endpoints:

```sh
ANISETTE_ANDROID_LIBS=./assets/local/android-4.9.6 \
ANISETTE_MACOS_BINARY=./assets/local/CoreADI-26.x86_64 \
ANISETTE_WINDOWS_BINARY=./assets/local/CoreADI.dll \
  sh scripts/verify-backends.sh
```

To run a single backend's live integration tests, select the corresponding command below. The macOS tests cover standard and extended V3 sessions, a custom fallback on a fresh identity and saved routing after a restart. They use temporary device identities without an Apple account.

```sh
ANISETTE_ANDROID_LIBS=./assets/local/android-4.9.6 \
  cargo test -p anisette-server live_android_http_restart_and_standard_v3 -- --ignored
ANISETTE_MACOS_BINARY=./assets/local/CoreADI-26.x86_64 \
  cargo test -p anisette-server live_macos_ -- --ignored --test-threads=1
ANISETTE_WINDOWS_BINARY=./assets/local/CoreADI.dll \
  cargo test -p anisette-server live_windows_http_restart_and_standard_v3 -- --ignored
```

### Offline binary load checks

To verify binary loading and VM initialization locally without contacting Apple:

```sh
cargo run -p adi-android --example boot -- ./assets/local/android-4.9.6
cargo run -p adi-macos --example inspect -- ./assets/local/CoreADI-26.x86_64
ANISETTE_MACOS_BINARY=./assets/local/CoreADI-26.x86_64 \
  cargo test -p adi-macos --test binary -- --ignored
ANISETTE_WINDOWS_BINARY=./assets/local/CoreADI.dll \
  cargo test -p adi-windows --test binary -- --ignored
```

## CI and container publishing

GitHub Actions (`.github/workflows/ci.yml`) runs formatting, Clippy, offline unit/integration tests, and rustdoc checks. On pushes to `main` and version tags (`v*`), native `linux/amd64` and `linux/arm64` runners build the Docker image (which verifies `--check` across all three backends during build), push per-architecture digests, and publish the multi-arch manifest to `ghcr.io/fdkevin0/anisette-server-rs`. On version tags (`v*`), CI also creates a GitHub Release with versioned GHCR container usage instructions and precompiled Linux binary archives (`anisette-server`, `import_apk`, and `import_itunes`).

## Workspace layout

| Crate | Responsibility |
| --- | --- |
| `anisette` | V1/V3 protocol, provisioning sessions, Apple HTTPS client, binary verification, guest heap and execution |
| `adi-android` | ELF loader, ARM64 calling convention, StoreServices exports, virtual state file and APK importer |
| `adi-macos` | Mach-O loader, `x86_64` daemon, CoreFoundation/XPC stubs and macOS state snapshot |
| `adi-windows` | PE loader, Win64 calling convention, Win32 API subset, Windows state snapshot and iTunes installer extractor |
| `anisette-server` | CLI, Hyper HTTP/WebSocket server, bounded worker pools, and private V1 identity persistence |

The three backends enable the optional `unicorn-engine` feature of `anisette`. The shared `guest` module maps memory, binds imports and enforces execution limits. Android and Windows share native ADI commands. The macOS daemon exchanges messages through XPC. Protocol-only users can omit Unicorn.

### Emulator boundaries

`Assets` holds verified images shared across workers. Each `Device` owns one runtime and its pending provisioning handle. A successful native finish consumes the handle before routing or state export. Cancellation takes the handle once, including on disconnect. The V1 worker publishes its request queue only after the device is ready and saves state before returning headers.

For the [pinned builds](compatibility.md), we traced the three HTTP restart and standard V3 tests plus the cancellation test. To repeat the measurement, count distinct symbols in the `guest::bind` hook by `guest::invoke` phase. Exclude arguments and results from logs. Startup includes native initialization and the macOS listener. A function can occur in both phases.

| Guest | Implemented | Observed | At startup | After startup | Only at startup |
| --- | ---: | ---: | ---: | ---: | ---: |
| Android | 26 | 20 | 9 | 15 | 5 |
| macOS | 90 | 80 | 35 | 60 | 20 |
| Windows | 77 | 60 | 45 | 38 | 22 |

All implemented names occur in the corresponding binaries' import tables, including the 17 Windows functions absent from this trace. Check error and cleanup paths before removing any handler. We checked the Windows conversion routines against all 256 byte values using the [Windows-1252 index](https://encoding.spec.whatwg.org/index-windows-1252.txt).

The pinned macOS executable exports only `__mh_execute_header`. Keep ADI framing separate from [XPC](https://developer.apple.com/documentation/XPC) message delivery and restore the daemon's boot objects even on failure. Goblin 0.10.7 matched all 131 bindings in this image but missed the weak binding in the [weak and lazy stream test](../crates/adi-macos/src/macho.rs).

For all four images, a precomputed load plan with 7,135 relocations and bindings took 352,770 bytes of JSON. A 3,223-byte version holding only table offsets still required the ELF, PE and Mach-O interpreters. Include the generator and validation code when comparing alternatives.

### Guest reset experiment

The server creates a separate VM per device. In a local profile, guest execution inside `emu_start` accounted for 93–96% of startup time after subtracting host hooks. An offline prototype kept the engine warm, restored the CPU to its state before the first guest instruction, compared all 4 KiB pages against the initial image, rewrote changed pages and rebuilt the Rust heap and OS state.

| Empty device startup and first state query | Fresh VM (ms) | Restored pages (ms) | Restored pages with translation cache flushed (ms) |
| --- | ---: | ---: | ---: |
| Android | 52.27 | 14.64 | 51.12 |
| macOS | 43.05 | 16.23 | 42.04 |
| Windows | 23.37 | 3.24 | 22.69 |

These are medians of five runs of 16 synthetic devices per mode on Linux x86-64 in release mode. Each process ran one untimed warm-up. The timings exclude image parsing, checkpoint creation, teardown and network I/O. Flushing translated code on every reset erased most of the speedup. In separate 2,048-cycle macOS runs, flushing every 64 resets reduced peak RSS from 136.6 to 26.3 MiB.

[Unicorn context restore](https://docs.rs/unicorn-engine/2.1.5/unicorn_engine/struct.Unicorn.html#method.context_restore) left Rust heap metadata, virtual files, TLS slots and fault status intact in a Windows control. With CPU and memory snapshots, all three backends reported regions with unreadable endpoints after the first restore. The explicit page reset passed full byte and mapping checks for 2,048 cycles per backend. Isolation between provisioned devices remains unverified.

## Lint policy

Workspace-wide lints are configured in the root `Cargo.toml` under `[workspace.lints]` and inherited by every crate (`[lints] workspace = true`). They enforce `unsafe_op_in_unsafe_fn`, `undocumented_unsafe_blocks`, `missing_errors_doc`, `wildcard_imports`, `dbg_macro`, `todo`, and rustdoc link checks.
