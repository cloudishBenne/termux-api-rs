# Performance & Static Zero-NDK `/dev/binder` Architecture — `termux-api-rs`

All measurements were collected on-device in Termux on Android 17 (SDK 37, `aarch64`, Qualcomm Oryon 8-core, SELinux `u:r:untrusted_app_27`). The release binary (`466 KB`, `opt-level = "z"`, fat LTO, `codegen-units = 1`, `panic = "abort"`, `strip = true`, `16 KiB` ELF page alignment) compiles as a **static `aarch64-unknown-linux-musl` ELF (`0 PT_INTERP`)** via `rust-lld` with **zero external Cargo dependencies** and **zero Android NDK requirement** (`0` `linker64`, `0` `libc.so`, `0` `libdl.so`, `0` Termux `LD_PRELOAD` overhead).

## Why Static `aarch64-unknown-linux-musl` Eliminates the Android Cold-Start Wall

Dynamic `aarch64-linux-android` binaries pay ~6-15 ms before `main()` even runs due to `/system/bin/linker64`, `libc.so`, `libdl.so`, 562 `BIND_NOW` relocations, and Termux's `LD_PRELOAD` (`libtermux-exec-ld-preload.so`, +8 ms alone). A static `musl` ELF has no `PT_INTERP`, bypassing the dynamic linker and `LD_PRELOAD` completely while keeping full Rust `std` (`std::thread::scope`, abstract Unix sockets, and `/system/bin/cmd` fallback) alongside inline `aarch64` `svc #0` `/dev/binder` syscalls.

## End-to-End Cold CLI Subprocess Latency (Wall Clock, Includes `fork` + `execve`)

Measured from Python `subprocess.run` (`time.perf_counter()`, `n = 25`, `0` failures, UTF-8/emoji parity verified):

| Command | Stock Termux (ART) | Dynamic Bionic (`/dev/binder`) | Static `musl` Min | Static `musl` Median | Static `musl` p95 | Speedup (vs. Stock) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `termux-api-rs --version` | — | 16.07 ms | **1.33 ms** | **1.47 ms** | 1.89 ms | — |
| `termux-wake-unlock` | 355.20 ms | 8.58 ms | **1.38 ms** | **1.50 ms** | 3.59 ms | **236.8x** |
| `termux-wake-lock` | 352.20 ms | 7.30 ms | **3.71 ms** | **3.84 ms** | 3.94 ms | **91.7x** |
| `termux-clipboard-get` | 327.81 ms | 16.06 ms | **3.48 ms** | **7.94 ms** | 8.38 ms | **41.3x** |
| `termux-clipboard-set` | 340.43 ms | 15.94 ms | **7.68 ms** | **7.99 ms** | 8.61 ms | **42.6x** |

## Hot-Path & 1-`ioctl` Kernel Binder Optimizations

1. **Deferred `BC_FREE_BUFFER` Piggybacking (`sys.rs`):** Reply buffers with no transferred handles are queued in an `AtomicU64` and prepended to the next `BC_TRANSACTION` `ioctl` (with full `write_pos` loop handling and `Drop` flush), cutting warm syscalls per transaction from 2 to **1**.
2. **512-Byte Inline Stack `ParcelBuf` + ASCII Single-Pass (`parcel.rs`):** Zero heap allocations on the common TX hot path (`checkService`, `ping`, `wake-*`, `open-url`, `clipboard-get`).
3. **Reusable Non-Blocking Diagnostic Pipe & `&[&str]` Fast Path:** Eliminates per-call `pipe2` + 2x `close` and ~16 `String::to_owned()` allocations per dispatch.
4. **No Unused `socket_input` Bind for Read Applets:** `termux-clipboard-get` binds only `socket_output` (saving 1x `getrandom` + `socket`/`bind`/`close`).

## Direct Android 17 System-Service Microbenchmarks (Static `svc #0`, 0 Termux)

Measured via `binder_microbench` (`aarch64-unknown-linux-musl`, `n = 50` per service):

- **`BinderClient::open` (`/dev/binder` + v8 + 128 KiB `mmap` + diag pipe):** **207 us**
- **Fail-closed error interception:** `Unknown command` in **674 us**, Java `SecurityException` in **372 us**
- **Warm in-process `TermuxService wake_unlock` (`n = 25`):** min **250 us**, median **437 us**, p95 **758 us**

| Android Service | Canonical Interface Descriptor | `checkService` Lookup | `PING_TRANSACTION` Min | `PING_TRANSACTION` Median | `PING_TRANSACTION` p95 |
| --- | --- | ---: | ---: | ---: | ---: |
| `display` | `android.hardware.display.IDisplayManager` | **53 us** | **12 us** | **20 us** | 44 us |
| `clipboard` | `android.content.IClipboard` | **67 us** | **15 us** | **21 us** | 34 us |
| `audio` | `android.media.IAudioService` | **69 us** | **12 us** | **23 us** | 40 us |
| `SurfaceFlinger` | `android.ui.ISurfaceComposer` | **89 us** | **18 us** | **28 us** | 89 us |
| `power` | `android.os.IPowerManager` | **91 us** | **15 us** | **19 us** | 23 us |
| `activity` | `android.app.IActivityManager` | **215 us** | **15 us** | **20 us** | 32 us |
