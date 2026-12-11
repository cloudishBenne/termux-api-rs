#![forbid(unsafe_code)]

use std::env;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use termux_rpc::framing::{FrameKind, MAX_FRAME_BYTES, OpCode};
use termux_rpc::lease::{DEFAULT_LEASE_TTL, DEFAULT_MAX_LEASE_TTL, LeaseConfig};
use termux_rpc::service::{RpcDispatcher, detect_android_package};
use termux_rpc::transport::{RpcClient, serve_stdio, serve_unix};

enum Mode {
    Help,
    Version,
    Serve {
        transport: ServeTransport,
        lease_ttl: Duration,
        max_lease_ttl: Duration,
        auto_lease: bool,
        package: Option<String>,
    },
    Call {
        socket: PathBuf,
        op: OpCode,
        payload: Vec<u8>,
        read_stdin: bool,
    },
    Bench {
        target: BenchTarget,
        iters: usize,
        package: Option<String>,
    },
}

enum ServeTransport {
    Stdio,
    Unix(PathBuf),
}

enum BenchTarget {
    Unix(PathBuf),
    StdioSelf,
}

fn print_usage() {
    println!(
        "termux-rpc {}\n\nUsage:\n  termux-rpc [serve] --stdio [--lease-ttl-ms <ms>] [--max-lease-ttl-ms <ms>] [--no-auto-lease] [--package <pkg>]\n  termux-rpc [serve] --unix <path> [--lease-ttl-ms <ms>] [--max-lease-ttl-ms <ms>] [--no-auto-lease] [--package <pkg>]\n  termux-rpc call --unix <path> <op> [args...]\n  termux-rpc bench (--unix <path> | --stdio) [--iters <N>] [--package <pkg>]\n\nSupported operations:\n  ping [msg]\n  doctor\n  clipboard-get\n  clipboard-set [text | -]\n  wake-lease [extend [ttl_ms] | status | release]\n  shutdown",
        env!("CARGO_PKG_VERSION")
    );
}

fn parse_ms_arg(flag: &str, val: Option<&String>) -> Result<Duration, String> {
    let raw = val.ok_or_else(|| format!("{flag} requires a millisecond value"))?;
    let ms = raw
        .parse::<u64>()
        .map_err(|_| format!("invalid value for {flag}: {raw:?}"))?;
    if ms == 0 {
        return Err(format!("{flag} must be > 0"));
    }
    Ok(Duration::from_millis(ms))
}

fn parse_serve_args(args: &[String]) -> Result<Mode, String> {
    let mut transport: Option<ServeTransport> = None;
    let mut lease_ttl = DEFAULT_LEASE_TTL;
    let mut max_lease_ttl = DEFAULT_MAX_LEASE_TTL;
    let mut auto_lease = true;
    let mut package = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--stdio" => {
                if transport.is_some() {
                    return Err("specify only one of --stdio or --unix <path>".to_owned());
                }
                transport = Some(ServeTransport::Stdio);
            }
            "--unix" => {
                if transport.is_some() {
                    return Err("specify only one of --stdio or --unix <path>".to_owned());
                }
                i += 1;
                let p = args
                    .get(i)
                    .ok_or_else(|| "--unix requires a socket path".to_owned())?;
                transport = Some(ServeTransport::Unix(PathBuf::from(p)));
            }
            "--lease-ttl-ms" => {
                i += 1;
                lease_ttl = parse_ms_arg("--lease-ttl-ms", args.get(i))?;
            }
            "--max-lease-ttl-ms" => {
                i += 1;
                max_lease_ttl = parse_ms_arg("--max-lease-ttl-ms", args.get(i))?;
            }
            "--no-auto-lease" => auto_lease = false,
            "--package" => {
                i += 1;
                let pkg = args
                    .get(i)
                    .ok_or_else(|| "--package requires an Android package name".to_owned())?;
                package = Some(pkg.clone());
            }
            other => return Err(format!("unknown serve option: {other}")),
        }
        i += 1;
    }

    let transport =
        transport.ok_or_else(|| "serve requires --stdio or --unix <path>".to_owned())?;
    Ok(Mode::Serve {
        transport,
        lease_ttl,
        max_lease_ttl,
        auto_lease,
        package,
    })
}

fn parse_call_args(args: &[String]) -> Result<Mode, String> {
    let mut socket: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--unix" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or_else(|| "--unix requires a socket path".to_owned())?;
                socket = Some(PathBuf::from(p));
                i += 1;
            }
            _ => break,
        }
    }
    let socket = socket.ok_or_else(|| "call requires --unix <path>".to_owned())?;
    let op_raw = args.get(i).ok_or_else(|| {
        "call requires an operation name (e.g. ping, doctor, clipboard-get)".to_owned()
    })?;
    let op = OpCode::parse_name(op_raw).ok_or_else(|| format!("unknown operation: {op_raw}"))?;
    let rest = &args[i + 1..];

    let (payload, read_stdin) = match op {
        OpCode::ClipboardSet => {
            if rest.is_empty() || (rest.len() == 1 && rest[0] == "-") {
                (Vec::new(), true)
            } else {
                (rest.join(" ").into_bytes(), false)
            }
        }
        OpCode::Ping | OpCode::WakeLease => (rest.join(" ").into_bytes(), false),
        OpCode::Doctor | OpCode::ClipboardGet | OpCode::Shutdown => {
            if !rest.is_empty() {
                return Err(format!("{} takes no extra arguments", op.as_str()));
            }
            (Vec::new(), false)
        }
    };

    Ok(Mode::Call {
        socket,
        op,
        payload,
        read_stdin,
    })
}

fn parse_bench_args(args: &[String]) -> Result<Mode, String> {
    let mut target: Option<BenchTarget> = None;
    let mut iters: usize = 100;
    let mut package = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--stdio" => target = Some(BenchTarget::StdioSelf),
            "--unix" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or_else(|| "--unix requires a socket path".to_owned())?;
                target = Some(BenchTarget::Unix(PathBuf::from(p)));
            }
            "--iters" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--iters requires a positive integer".to_owned())?;
                iters = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --iters value: {raw:?}"))?;
                if iters == 0 {
                    return Err("--iters must be > 0".to_owned());
                }
            }
            "--package" => {
                i += 1;
                let pkg = args
                    .get(i)
                    .ok_or_else(|| "--package requires a package name".to_owned())?;
                package = Some(pkg.clone());
            }
            other => return Err(format!("unknown bench option: {other}")),
        }
        i += 1;
    }

    let target = target.ok_or_else(|| "bench requires --unix <path> or --stdio".to_owned())?;
    Ok(Mode::Bench {
        target,
        iters,
        package,
    })
}

fn parse_cli(args: &[String]) -> Result<Mode, String> {
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help") => Ok(Mode::Help),
        Some("-V" | "--version") => Ok(Mode::Version),
        Some("serve") => parse_serve_args(&args[1..]),
        Some("--stdio" | "--unix") => parse_serve_args(args),
        Some("call") => parse_call_args(&args[1..]),
        Some("bench") => parse_bench_args(&args[1..]),
        Some(other) => Err(format!("unknown subcommand: {other}")),
    }
}

fn run_bench_on_client<R: Read, W: Write>(
    label: &str,
    client: &mut RpcClient<R, W>,
    iters: usize,
) -> Result<(), String> {
    let run_op = |client: &mut RpcClient<R, W>,
                  name: &str,
                  op: OpCode,
                  payload: &[u8]|
     -> Result<(), String> {
        // Warmup
        for _ in 0..5 {
            let resp = client
                .call(op, payload.to_vec())
                .map_err(|e| format!("{name} warmup failed: {e}"))?;
            if resp.kind != FrameKind::ResponseOk {
                return Err(format!(
                    "{name} warmup returned error ({}): {}",
                    resp.code,
                    String::from_utf8_lossy(&resp.payload)
                ));
            }
        }
        let mut samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let resp = client
                .call(op, payload.to_vec())
                .map_err(|e| format!("{name} failed: {e}"))?;
            let us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
            if resp.kind != FrameKind::ResponseOk {
                return Err(format!(
                    "{name} returned error ({}): {}",
                    resp.code,
                    String::from_utf8_lossy(&resp.payload)
                ));
            }
            samples.push(us);
        }
        samples.sort_unstable();
        let min = samples[0];
        let med = samples[samples.len() / 2];
        let p95 = samples[(samples.len() * 95) / 100];
        let max = samples[samples.len() - 1];
        println!(
            "{label} {name:<18} iters={iters} min={min}us med={med}us p95={p95}us max={max}us"
        );
        Ok(())
    };

    run_op(client, "ping", OpCode::Ping, b"")?;
    run_op(
        client,
        "clipboard-set",
        OpCode::ClipboardSet,
        b"termux-rpc-bench-payload",
    )?;
    run_op(client, "clipboard-get", OpCode::ClipboardGet, b"")?;
    run_op(
        client,
        "wake-lease-extend",
        OpCode::WakeLease,
        b"extend 5000",
    )?;
    run_op(client, "wake-lease-status", OpCode::WakeLease, b"status")?;
    run_op(client, "wake-lease-release", OpCode::WakeLease, b"release")?;
    Ok(())
}

fn run_bench_mode(
    target: BenchTarget,
    iters: usize,
    package: Option<String>,
) -> Result<(), String> {
    match target {
        BenchTarget::Unix(path) => {
            let mut client = RpcClient::connect_unix(&path)
                .map_err(|e| format!("connect {} failed: {e}", path.display()))?;
            run_bench_on_client("unix", &mut client, iters)
        }
        BenchTarget::StdioSelf => {
            let exe = env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
            let mut cmd = Command::new(exe);
            cmd.args(["serve", "--stdio"]);
            if let Some(pkg) = package {
                cmd.args(["--package", &pkg]);
            }
            let mut child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| format!("spawn --stdio child failed: {e}"))?;
            let child_in = child
                .stdin
                .take()
                .ok_or_else(|| "missing child stdin".to_owned())?;
            let child_out = child
                .stdout
                .take()
                .ok_or_else(|| "missing child stdout".to_owned())?;
            let mut client = RpcClient::from_parts(child_out, child_in);
            let res = run_bench_on_client("stdio", &mut client, iters);
            let _ = client.call(OpCode::Shutdown, Vec::new());
            drop(client);
            let _ = child.wait();
            res
        }
    }
}

fn run(mode: Mode) -> Result<(), String> {
    match mode {
        Mode::Help => {
            print_usage();
            Ok(())
        }
        Mode::Version => {
            println!("termux-rpc {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Mode::Serve {
            transport,
            lease_ttl,
            max_lease_ttl,
            auto_lease,
            package,
        } => {
            let pkg = detect_android_package(package.as_deref());
            let mut cfg = LeaseConfig::new(pkg);
            cfg.default_ttl = lease_ttl;
            cfg.max_ttl = max_lease_ttl;
            cfg.auto_acquire_on_rpc = auto_lease;
            let mut dispatcher = RpcDispatcher::android_default(cfg);

            match transport {
                ServeTransport::Stdio => {
                    let mut stdin = io::stdin().lock();
                    let mut stdout = io::stdout().lock();
                    serve_stdio(&mut stdin, &mut stdout, &mut dispatcher, MAX_FRAME_BYTES)
                        .map_err(|e| format!("stdio server error: {e}"))
                }
                ServeTransport::Unix(path) => {
                    serve_unix(&path, &mut dispatcher, None, MAX_FRAME_BYTES)
                        .map_err(|e| format!("unix server error: {e}"))
                }
            }
        }
        Mode::Call {
            socket,
            op,
            mut payload,
            read_stdin,
        } => {
            if read_stdin {
                io::stdin()
                    .read_to_end(&mut payload)
                    .map_err(|e| format!("stdin read failed: {e}"))?;
            }
            let mut client = RpcClient::connect_unix(&socket)
                .map_err(|e| format!("connect {} failed: {e}", socket.display()))?;
            let resp = client
                .call(op, payload)
                .map_err(|e| format!("rpc call failed: {e}"))?;
            if resp.kind == FrameKind::ResponseOk {
                if !resp.payload.is_empty() {
                    let mut out = io::stdout().lock();
                    out.write_all(&resp.payload)
                        .map_err(|e| format!("stdout write failed: {e}"))?;
                    if !matches!(op, OpCode::ClipboardGet) && !resp.payload.ends_with(b"\n") {
                        out.write_all(b"\n")
                            .map_err(|e| format!("stdout write failed: {e}"))?;
                    }
                    out.flush()
                        .map_err(|e| format!("stdout flush failed: {e}"))?;
                }
                Ok(())
            } else {
                Err(format!(
                    "rpc error (code {}): {}",
                    resp.code,
                    String::from_utf8_lossy(&resp.payload)
                ))
            }
        }
        Mode::Bench {
            target,
            iters,
            package,
        } => run_bench_mode(target, iters, package),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = match parse_cli(&args) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("termux-rpc: {msg}");
            return ExitCode::from(2);
        }
    };
    match run(mode) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("termux-rpc: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Mode, ServeTransport, parse_cli};
    use termux_rpc::framing::OpCode;

    #[test]
    fn parses_serve_call_and_bench_cli_forms() {
        assert!(matches!(
            parse_cli(&["--stdio".to_owned()]).expect("shorthand stdio"),
            Mode::Serve {
                transport: ServeTransport::Stdio,
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&[
                "serve".to_owned(),
                "--unix".to_owned(),
                "/tmp/a.sock".to_owned(),
                "--lease-ttl-ms".to_owned(),
                "5000".to_owned(),
            ])
            .expect("serve unix"),
            Mode::Serve {
                transport: ServeTransport::Unix(_),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&[
                "call".to_owned(),
                "--unix".to_owned(),
                "/tmp/a.sock".to_owned(),
                "clipboard-set".to_owned(),
                "hello".to_owned(),
                "world".to_owned(),
            ])
            .expect("call clip set"),
            Mode::Call {
                op: OpCode::ClipboardSet,
                ref payload,
                read_stdin: false,
                ..
            } if payload == b"hello world"
        ));
        assert!(
            parse_cli(&[
                "serve".to_owned(),
                "--lease-ttl-ms".to_owned(),
                "0".to_owned()
            ])
            .is_err()
        );
    }
}
