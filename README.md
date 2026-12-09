# termux-api-rs

A zero-bloat, pure-Rust multi-call drop-in replacement for Android **Termux:API** CLI tools.

Stock `termux-*` commands shell out through `$PREFIX/bin/am`, booting an ART JVM on every single
invocation (~300–400 ms per call). `termux-api-rs` talks directly to `/system/bin/cmd` and
abstract Unix sockets — cutting end-to-end latency by **~5–7x** while automatically falling back to
stock binaries if anything is unavailable.

## Architecture

- **`crates/termux-ipc`:** Reusable pure-Rust Android IPC library (`#![forbid(unsafe_code)]`,
  CSPRNG abstract Unix sockets, `/system/bin/cmd` broadcast/service/view helpers, bounded I/O and
  hard deadlines).
- **`crates/termux-api-rs`:** Single multi-call binary dispatching via `argv[0]` symlink or
  subcommand (`termux-api-rs <applet>`).
- **`xtask`:** Compiled local gates (`cargo xtask check`, `android-clippy`, `android-build`,
  atomic SHA256 `deploy`, `deps-check`).

## Quick development loop

```bash
cargo xtask check
cargo xtask android-clippy
cargo xtask android-build
cargo xtask deploy --ssh <termux-host> --target android
```

See [`AGENTS.md`](AGENTS.md) for verified upstream Termux intent specifications and the
parity/latency hillclimbing workflow.
