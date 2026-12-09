# Performance & Android `/dev/binder` Architecture — `termux-api-rs`

All measurements were collected on-device in Termux on Android 17 (SDK 37, `aarch64`, Qualcomm Oryon 8-core, SELinux `u:r:untrusted_app_27`). The release binary (`374 KB`, `opt-level = "z"`, fat LTO, `codegen-units = 1`, `panic = "abort"`, `strip = true`) compiles with **zero external Cargo dependencies** (`Cargo.lock` contains only workspace crates, `0` `libc` crate, `0` `libbinder_ndk.so`).

## 3-Tier Fail-Closed IPC Hierarchy

1. **Tier 1 — Direct `/dev/binder` (`crates/termux-binder`):** Inline `aarch64` `svc #0` syscalls (`openat`, `ioctl`, `mmap`, `munmap`, `pipe2`, `read`, `close`, `ppoll`, `getrandom`) with a process-cached `android.app.IActivityManager` handle, non-blocking fail-closed diagnostic pipe, and `ppoll(2)` abstract Unix socket engine (`0` child processes; `0` background threads for read/service applets, stack-borrowed `std::thread::scope` feeder for `stdin` write applets).
2. **Tier 2 — `/system/bin/cmd` (`crates/termux-ipc`):** Zero-polling kernel-blocking `accept(2)` / `waitpid(2)` fallback (selectable explicitly via `TERMUX_API_RS_DISABLE_BINDER=1`).
3. **Tier 3 — Stock Termux scripts:** Automatic fallback to `/data/data/com.termux/files/usr/bin/termux-*`.

## Direct Android 17 System-Service Microbenchmarks (In-Process `svc #0`, 0 Termux)

Measured via `cargo build --release --target aarch64-linux-android -p termux-binder --example binder_microbench`:

- **`BinderClient::open` (`/dev/binder` + protocol v8 verify + 128 KiB `mmap`):** **99–271 µs**
- **Fail-closed invalid subcommand rejection:** **741 µs** (`Unknown command: ...` and Java `SecurityException` caught via non-blocking pipe despite `BR_REPLY = 0`)

| Android Service | Canonical Interface Descriptor | `checkService` Lookup | `PING_TRANSACTION` Min | `PING_TRANSACTION` Median | `PING_TRANSACTION` p95 |
| --- | --- | ---: | ---: | ---: | ---: |
| `SurfaceFlinger` | `android.ui.ISurfaceComposer` | **38 µs** | **16 µs** | **23 µs** | 48 µs |
| `display` | `android.hardware.display.IDisplayManager` | **67 µs** | **12 µs** | **16 µs** | 32 µs |
| `audio` | `android.media.IAudioService` | **101 µs** | **12 µs** | **16 µs** | 24 µs |
| `clipboard` | `android.content.IClipboard` | **109 µs** | **14 µs** | **21 µs** | 44 µs |
| `power` | `android.os.IPowerManager` | **226 µs** | **16 µs** | **26 µs** | 39 µs |
| `activity` | `android.app.IActivityManager` | **159–347 µs** | **20 µs** | **29 µs** | 45 µs |

*`n = 50` synchronous `BC_TRANSACTION` -> `BR_REPLY` kernel roundtrips per service; handle slot `1` cleanly acquired and released (`BC_RELEASE` + `BC_DECREFS`) across all iterations with zero handle leaks.*

## In-Process `termux-ipc` & `termux-binder` Latency (No Outer `execve`)

Long-lived Rust callers (daemons, multiplexers, native apps) linking `termux-binder` / `termux-ipc` bypass the ~4.8 ms Android Bionic process-spawn floor completely:

| Operation | Stock CLI (ART JVM) | Tier 2 In-Process (`cmd`) | Tier 1 In-Process (`/dev/binder`) | Speedup vs. Stock |
| --- | ---: | ---: | ---: | ---: |
| `termux-wake-unlock` (`shell_activity`, warm) | 355.20 ms | 9.65 ms | **0.32–0.89 ms** | **~400–1,099x** |
| `termux-clipboard-get` (`invoke_api`, warm) | 327.81 ms | 11.56 ms | **2.52–3.62 ms** | **~90–130x** |
| `termux-clipboard-set` (`invoke_api`, warm) | 340.43 ms | 12.05 ms | **6.46–7.92 ms** | **~43–53x** |

### Sub-Millisecond Phase Profile (`TERMUX_API_RS_PROFILE=1`, Tier 1 `/dev/binder`)

- **`termux-clipboard-get` (`2,518–3,617 µs` total in-process):**
  - CSPRNG (`SYS_GETRANDOM`) + 2× abstract socket `bind`: **21–35 µs**
  - `SHELL_COMMAND_TRANSACTION` broadcast to `TermuxApiReceiver`: **2,366–3,548 µs**
  - `out_accept`: **23–72 µs**, `out_eof`: **21–65 µs**, `reap`: **0 µs**
- **`termux-clipboard-set` (`6,457–7,919 µs` total in-process):**
  - `bind`: **26–32 µs**, concurrent scoped `in_accept` @ **3,384–3,611 µs**, `in_write` @ **3,463–3,684 µs**
  - `tx` completion: **6,378–7,821 µs**, `out_accept`: **7–11 µs**, `out_eof`: **18–21 µs**
- **`termux-wake-lock` / `termux-wake-unlock` (`791–1,567 µs` cold handle -> warm in-process):**
  - Single process-cached `SHELL_COMMAND_TRANSACTION` with fail-closed pipe check.

## End-to-End Cold CLI Subprocess Latency (Wall Clock, Includes Android `fork` + `execve`)

Measured from Python `subprocess.run` (`time.perf_counter()`, `n = 25`, `0` failures, `10/10` rapid-fire UTF-8/emoji set/get parity):

| Command | Stock Median | Tier 2 (`cmd`) Median | Tier 1 (`/dev/binder`) Min | Tier 1 (`/dev/binder`) Median | Speedup (vs. Stock) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Floor: `/system/bin/true` | — | 5.15–6.49 ms | 4.61 ms | 5.15 ms | — |
| Floor: `termux-api-rs --version` | — | 4.84–5.42 ms | 3.33 ms | 4.84 ms | — |
| `termux-wake-lock` | 352.20 ms | 12.67 ms | **6.24 ms** | **7.30 ms** | **48.2x** |
| `termux-wake-unlock` | 355.20 ms | 12.61 ms | **7.15 ms** | **7.80 ms** | **45.5x** |
| `termux-clipboard-get` | 327.81 ms | 14.51 ms | **7.49 ms** | **12.65 ms** | **25.9x** |
| `termux-clipboard-set` (args / stdin) | 340.43 ms | 15.07–15.96 ms | **15.82 ms**\* | **15.94 ms**\* | **21.4x** |

*\*Measured while idle DVFS governor paced `termux-api-rs --version` at `16.04 ms` median (`6.46 ms` verified in-process).*

## Verified Android 17 Binder Wire-Format & Kernel Invariants

1. **`SYST` Interface Token Header:** On Android 17, `Parcel::writeInterfaceToken` writes `0x8000_0000_u32` (strict-mode policy bit), `-1_i32` (`UNSET_WORKSOURCE`), `0x5359_5354_u32` (`'SYST'`), followed by `UTF-16LE` `String16` padded to 4 bytes.
2. **`IServiceManager::checkService`:** Transaction code `3` on context-manager handle `0` with `TF_ACCEPT_FDS` (`0x10`) and a `UTF-16LE` service identifier.
3. **Kernel Handle Refcount Ordering:** `BC_INCREFS` and `BC_ACQUIRE` **must** be submitted to `/dev/binder` *before* `BC_FREE_BUFFER` releases the `BR_REPLY` buffer; freeing the reply buffer first drops the transient kernel reference and causes subsequent transactions on that handle to fail with `-EINVAL` (`BR_FAILED_REPLY`).
4. **Why `libbinder_ndk.so` Cannot Send `SHELL_COMMAND_TRANSACTION`:** `AIBinder_transact` rejects transaction codes above `LAST_CALL_TRANSACTION` (`0x00ff_ffff`) in userspace with `-EBADMSG` (`-74`), blocking `SHELL_COMMAND_TRANSACTION` (`0x5f43_4d44`). Direct `/dev/binder` ioctls have no such userspace gate.
5. **Fail-Closed `ShellCommand` Error Detection:** `Binder.onTransact(SHELL_COMMAND_TRANSACTION)` writes `NoException` (`i32 = 0`) in its `finally` block even when the subcommand is invalid or throws a caught `SecurityException`. Attaching a non-blocking pipe (`pipe2(O_CLOEXEC | O_NONBLOCK)`) to `out_fd`/`err_fd` captures diagnostics (`Unknown command:`, `Error:`, `Security exception`, `Exception occurred`) without requiring `BC_ENTER_LOOPER`.
6. **Concurrent `socket_input` Feeding for Broadcasts:** `ActivityManagerShellCommand` blocks `broadcast` synchronously until `TermuxApiReceiver`'s `PendingResult.finish()` fires (or Android's 60s background broadcast timeout expires). Write applets (`clipboard-set`) must feed `socket_input` concurrently while `SHELL_COMMAND_TRANSACTION` is in flight.
7. **Android Seccomp vs. `io_uring`:** `untrusted_app_27` seccomp filters terminate `io_uring_setup` (`__NR_io_uring_setup = 425`) immediately with `SIGSYS` (signal 31). Use `ppoll(2)` / `epoll(7)` exclusively on Android.
