//! Standalone microsecond (`/dev/binder` `svc #0`) benchmark across Android system services.

#![forbid(unsafe_code)]

use std::process::ExitCode;
use std::time::Instant;

use termux_binder::{BinderClient, BinderError};

const SERVICES: &[&str] = &[
    "activity",
    "power",
    "clipboard",
    "audio",
    "display",
    "SurfaceFlinger",
];

fn summarize_us(samples: &mut [u128]) -> (u128, u128, u128, u128) {
    samples.sort_unstable();
    let len = samples.len();
    let min = samples[0];
    let med = samples[len / 2];
    let p95_idx = (len * 95).div_ceil(100).saturating_sub(1);
    let p95 = samples[p95_idx];
    let max = samples[len - 1];
    (min, med, p95, max)
}

fn probe_service(client: &BinderClient, name: &str) {
    let t_lookup = Instant::now();
    let handle = match client.check_service(name) {
        Ok(h) => h,
        Err(err) => {
            println!("  {name:<16} -> unavailable ({err})");
            return;
        }
    };
    let lookup_us = t_lookup.elapsed().as_micros();

    let iface = client
        .interface_descriptor(handle)
        .unwrap_or_else(|err| format!("<err: {err}>"));

    let mut pings = Vec::with_capacity(50);
    for _ in 0..50 {
        let t0 = Instant::now();
        if let Err(err) = client.ping(handle) {
            println!("  {name:<16} -> ping failed ({err})");
            client.release_handle(handle);
            return;
        }
        pings.push(t0.elapsed().as_micros());
    }
    client.release_handle(handle);

    let hid = handle.0;
    let (min, med, p95, max) = summarize_us(&mut pings);
    println!(
        "  {name:<15} handle={hid:<2} lookup={lookup_us:>4}us | PING(n=50) min={min:>3}us med={med:>3}us p95={p95:>3}us max={max:>4}us | {iface}"
    );
}

fn verify_fail_closed_checks() -> Result<(), String> {
    let bad_args = vec!["definitely-invalid-subcmd".to_owned()];
    let t_err = Instant::now();
    match termux_binder::shell_activity(&bad_args) {
        Err(BinderError::CommandFailed(msg)) => {
            let dt = t_err.elapsed().as_micros();
            println!("  caught invalid subcmd fail-closed in {dt}us: [{msg}]");
        }
        other => return Err(format!("expected CommandFailed, got: {other:?}")),
    }

    let sec_args = vec!["get-current-user".to_owned()];
    let t_sec = Instant::now();
    match termux_binder::shell_activity(&sec_args) {
        Ok(()) => {
            let dt = t_sec.elapsed().as_micros();
            println!("  get-current-user permitted in {dt}us");
        }
        Err(BinderError::CommandFailed(msg)) => {
            let dt = t_sec.elapsed().as_micros();
            let first_line = msg.lines().next().unwrap_or(&msg);
            println!("  caught SecurityException fail-closed in {dt}us: [{first_line}]");
        }
        Err(other) => return Err(format!("unexpected error on get-current-user: {other:?}")),
    }
    Ok(())
}

fn bench_shell_activity(label: &str, raw_args: &[&str]) -> Result<(), String> {
    let args: Vec<String> = raw_args.iter().map(|s| (*s).to_owned()).collect();
    let mut samples = Vec::with_capacity(25);
    for _ in 0..25 {
        let t0 = Instant::now();
        termux_binder::shell_activity(&args).map_err(|err| err.to_string())?;
        samples.push(t0.elapsed().as_micros());
    }
    let (min, med, p95, max) = summarize_us(&mut samples);
    println!("  {label:<38} n=25 min={min:>4}us med={med:>4}us p95={p95:>4}us max={max:>5}us");
    Ok(())
}

fn main() -> ExitCode {
    let t0 = Instant::now();
    let client = match BinderClient::open() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("BinderClient::open: {err}");
            return ExitCode::FAILURE;
        }
    };
    let open_us = t0.elapsed().as_micros();
    println!("BinderClient::open (/dev/binder + v8 + 128KiB mmap): {open_us}us");
    println!("--- DIRECT ANDROID SYSTEM SERVICES (0 Termux, 0 NDK libs, 0 libc crate) ---");
    for &svc in SERVICES {
        probe_service(&client, svc);
    }

    println!("--- FAIL-CLOSED ERROR DETECTION CHECKS ---");
    if let Err(err) = verify_fail_closed_checks() {
        eprintln!("fail-closed check error: {err}");
        return ExitCode::FAILURE;
    }

    println!("--- WARM IN-PROCESS shell_activity (fail-closed diagnostic pipe) ---");
    if let Err(err) = bench_shell_activity(
        "TermuxService wake_unlock",
        &[
            "start-service",
            "--user",
            "0",
            "-a",
            "com.termux.service_wake_unlock",
            "com.termux/com.termux.app.TermuxService",
        ],
    ) {
        eprintln!("wake_unlock failed: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
