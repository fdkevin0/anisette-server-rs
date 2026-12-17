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
- HTTP routing (`404`/`405` with `Allow`, `GET`/`HEAD /v3/client_info`, `POST /v3/get_headers`), payload limits, body timeouts, and WebSocket `Origin`/key validation
- WebSocket message timeouts, disconnection, and graceful shutdown
- Private state directory permissions (`0700`/`0600`), flock exclusion, and atomic saves
- ELF, Mach-O, and PE loader bounds and segment overlap checks
- Guest heap allocation, W^X memory protection, TLS slot reuse, exact instruction limits and fault ordering

## Real-backend validation

With all three pinned Apple binaries prepared locally, run the full live test suite against Apple's provisioning endpoints:

```sh
ANISETTE_ANDROID_LIBS=./assets/local/android-4.9.6 \
ANISETTE_MACOS_BINARY=./assets/local/CoreADI-26.x86_64 \
ANISETTE_WINDOWS_BINARY=./assets/local/CoreADI.dll \
  sh scripts/verify-backends.sh
```

Each restart test interleaves two temporary identities and checks machine IDs and routing. It also verifies that a corrupt V1 record survives a failed startup unchanged and that startup succeeds after repair. The macOS tests cover extended V3 sessions and a custom fallback. No Apple account is needed.

For a storage change, provision a temporary V1 directory with the previous release. Restart with the candidate build, then roll back to the previous release. Stop each process before starting the next. After each switch, send the preceding record to V3 before issuing a V1 request that could overwrite it. Check that the machine ID, routing and static headers stay the same. Discard the temporary identity and keep secrets out of logs.

To select one backend, use the corresponding command below.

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

`Assets` holds verified images shared across workers. A V3 WebSocket validates the identifier before loading the selected backend. Each `Device` owns one runtime and its pending provisioning handle. A successful native finish consumes the handle before routing or state export. Cancellation takes the handle once, including on disconnect. The V1 worker publishes its request queue only after the device is ready and saves state before returning headers.

Android stores one raw file. macOS and Windows share the [snapshot file codec](../crates/anisette/src/guest/files.rs). Each platform validates paths and replays writes through its own filesystem to preserve quotas and descriptor allocation. A failed restore discards the entire temporary filesystem.

V3 drops the HTTP body before decoding Base64 and releases the decoded input when device restoration finishes. V1 borrows unescaped Base64 on read and streams the encoded bytes into a buffered temporary file on save. File lengths only guide allocation. Reads still stop one byte past the limit so oversized inputs are rejected.

V1 drains the buffer before syncing and renaming the file, then syncs the containing directory. To check partial writes on Linux, run the store in a disposable process with a 640-byte file limit and `SIGXFSZ` ignored. Save a smaller record, then try 1,200-byte and 32,768-byte states. Both saves must return `EFBIG` and leave only the original record and lock.

Windows clears the entire 1 MiB stack before installing each return address. Reusing a 4 KiB zero page avoids a temporary 1 MiB allocation on every call. Remapping the stack instead cost four minor page faults per unprovisioned query over 24,576 queries on Linux x86-64.

For the [pinned builds](compatibility.md), we traced the three HTTP restart and standard V3 tests plus the cancellation test. To repeat the measurement, count distinct symbols in the `guest::bind` hook by `guest::invoke` phase. Exclude arguments and results from logs. Startup includes native initialization and the macOS listener. A function can occur in both phases.

| Guest | Implemented | Observed | At startup | After startup | Only at startup |
| --- | ---: | ---: | ---: | ---: | ---: |
| Android | 26 | 20 | 9 | 15 | 5 |
| macOS | 90 | 80 | 35 | 60 | 20 |
| Windows | 77 | 60 | 45 | 38 | 22 |

All implemented names occur in the corresponding binaries' import tables, including the 17 Windows functions absent from this trace. Check error and cleanup paths before removing any handler. We checked the Windows conversion routines against all 256 byte values using the [Windows-1252 index](https://encoding.spec.whatwg.org/index-windows-1252.txt).

The pinned macOS executable exports only `__mh_execute_header`. Keep ADI framing separate from [XPC](https://developer.apple.com/documentation/XPC) message delivery and restore the daemon's boot objects even on failure. Goblin 0.10.7 matched all 131 bindings in this image but missed the weak binding in the [weak and lazy stream test](../crates/adi-macos/src/macho.rs).

For all four images, a precomputed load plan with 7,135 relocations and bindings took 352,770 bytes of JSON. A 3,223-byte version holding only table offsets still required the ELF, PE and Mach-O interpreters. Include the generator and validation code when comparing alternatives.

### Instruction accounting

Each device keeps its own VM. [`guest::invoke`](../crates/anisette/src/guest.rs) gives every native call five seconds and 50 million instructions. The [block hook](https://docs.rs/unicorn-engine/2.1.5/unicorn_engine/struct.Unicorn.html#method.add_block_hook) reports a byte length. We check the address and length against [Unicorn's translation](https://docs.rs/unicorn-engine/2.1.5/unicorn_engine/struct.Unicorn.html#method.ctl_request_cache) and charge its instruction count on every visit, including jumps to cached code.

Keep this check on ARM64 too. In a Unicorn 2.1.5 probe, switching to Thumb produced a four-byte block with two instructions. Dividing the byte length by four would undercount it. Moving Android code above 4 GiB to exclude Thumb gave no speedup over 72 V3 requests.

If only part of a block fits, the VM stops at its first instruction. Flushing the translation cache lets Unicorn install its instruction counter for the remaining instructions, with only the unused time. The [x86-64 test](../crates/adi-macos/src/runtime.rs) returns on instruction 50,000,000 and stops just before the same return with one extra instruction. The [ARM64 test](../crates/adi-android/src/runtime.rs) checks a memory fault in the permitted prefix.

In a separate instrumented run of the live suite, an independent code hook counted 306,343,981 executed instructions. Its total matched the block charges on each of 413 completed calls. For a Unicorn upgrade, repeat this comparison with the code hook registered before import hooks. Log counts only and measure performance with the extra hook removed.

Median loopback request times in milliseconds on Linux x86-64, Ryzen 5 7500F, Rust 1.100.0, release builds. Each pair compares the previous per-instruction counter against block accounting on the same shared guest runtime.

| Backend | V3 headers | Four concurrent V3 headers | V1 headers |
| --- | ---: | ---: | ---: |
| Android | 256.71 → 67.38 | 269.59 → 71.85 | 17.98 → 7.00 |
| macOS | 346.33 → 74.90 | 363.74 → 80.29 | 55.01 → 17.02 |
| Windows | 258.62 → 61.00 | 271.08 → 65.27 | 84.34 → 13.99 |

For each backend, start both builds in alternating order for six pairs of runs. Give each process a private copy of the same temporary V1 identity. Use a fixed V3 request from that snapshot and check the machine ID, routing and a nonempty OTP on every response. After one warm-up per endpoint, time 12 requests per endpoint and four batches of four synchronized V3 requests per run. Warm up the concurrent connections with one extra batch. Batch time runs from the first send to the last response body. Provisioning and process startup are excluded.

### Earlier guest reset experiment

The reset and template experiments below used the previous per-instruction counter. In a local profile, guest execution inside `emu_start` accounted for 93–96% of startup time after subtracting host hooks. An offline prototype kept the engine warm, restored the CPU to its state before the first guest instruction, compared all 4 KiB pages against the initial image, rewrote changed pages and rebuilt the Rust heap and OS state.

| Empty device startup and first state query | Fresh VM (ms) | Restored pages (ms) | Restored pages with translation cache flushed (ms) |
| --- | ---: | ---: | ---: |
| Android | 52.27 | 14.64 | 51.12 |
| macOS | 43.05 | 16.23 | 42.04 |
| Windows | 23.37 | 3.24 | 22.69 |

These are medians of five runs of 16 synthetic devices per mode on Linux x86-64 in release mode. Each process ran one untimed warm-up. The timings exclude image parsing, checkpoint creation, teardown and network I/O. Flushing translated code on every reset erased most of the speedup. In separate 2,048-cycle macOS runs, flushing every 64 resets reduced peak RSS from 136.6 to 26.3 MiB.

[Unicorn context restore](https://docs.rs/unicorn-engine/2.1.5/unicorn_engine/struct.Unicorn.html#method.context_restore) left Rust heap metadata, virtual files, TLS slots and fault status intact in a Windows control. With CPU and memory snapshots, all three backends reported regions with unreadable endpoints after the first restore. The explicit page reset passed full byte and mapping checks for 2,048 cycles per backend. Isolation between provisioned devices remains unverified.

### Isolated guest templates

A second offline experiment separated code translation from device initialization. A disposable VM recorded the executable block starts reached during an empty boot and first state query. A new VM [translated those blocks](https://docs.rs/unicorn-engine/2.1.5/unicorn_engine/struct.Unicorn.html#method.ctl_request_cache) before boot. A single-threaded Linux process kept this template and [forked](https://man7.org/linux/man-pages/man2/fork.2.html) one child per synthetic device. Only the child initialized its device. The server still creates independent VMs.

| Guest | Fresh VM (ms) | Reset in place (ms) | Child from translated template (ms) | Four fresh VMs (MiB) | Template and four children (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Android | 51.65 | 18.32 | 20.98 | 47.99 | 20.69 |
| macOS | 43.59 | 19.42 | 22.16 | 44.06 | 22.13 |
| Windows | 23.66 | 5.20 | 7.91 | 38.60 | 25.63 |

Times are median per-device costs over six release runs of 16 sequential devices on a Ryzen 5 7500F. They include preparation, startup, the first state query, child exit and reaping where applicable, and teardown. Image parsing and network I/O are excluded. Forking a cold VM or translating every new VM separately gave no speedup. Resetting in place was fastest but required restoring mutable device state after each use.

The translated template first beat fresh creation at three sequential devices, or three batches of four simultaneous starts. Each batch used four new threads or four child processes and waited for all four to finish. Memory is median total [proportional set size](https://www.kernel.org/doc/html/latest/filesystems/proc.html) over four runs with devices held after the query. A single device used 0.9–2.3 MiB more with a template.

For 2,048 cycles per backend, we compared all guest pages, mappings, ABI argument and result registers, the program counter, Rust heap metadata and virtual OS state before boot and in the parent after each child exited. Separate children modified files and memory before a guest fault or forced exit. In 128 additional trials per backend, each child and two fresh VMs with the same synthetic identity called the same imports in the same order.

Those checks covered empty devices. A subsequent Linux service prototype used a dedicated single-threaded parent and one child per V3 job. With provisioned state, median latency over 12 sequential V3 header requests improved by only 5–12% against the same build in direct mode. The first request was slower on all three backends. Block accounting gave larger gains while keeping the existing worker model. The server ships without a fork mode.

## Lint policy

Workspace-wide lints are configured in the root `Cargo.toml` under `[workspace.lints]` and inherited by every crate (`[lints] workspace = true`). They enforce `unsafe_op_in_unsafe_fn`, `undocumented_unsafe_blocks`, `missing_errors_doc`, `wildcard_imports`, `dbg_macro`, `todo`, and rustdoc link checks.
