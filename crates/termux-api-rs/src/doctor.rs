use std::env;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Instant;

use termux_binder::{BinderClient, BinderError, ServiceHandle};

const TERMUX_PACKAGE: &str = "com.termux";
const DOCTOR_WAKE_TAG: &str = "termux-api-rs:doctor";

const EXPECTED_SERVICES: &[(&str, &str)] = &[
    ("activity", "android.app.IActivityManager"),
    ("clipboard", "android.content.IClipboard"),
    ("power", "android.os.IPowerManager"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorMode {
    Full,
    Status,
    Json,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeState {
    Ok,
    Drift,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub name: &'static str,
    pub state: ProbeState,
    pub elapsed_us: u64,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StampStatus {
    Initial,
    Unchanged,
    Updated { previous: String },
    Unavailable,
}

pub fn parse_doctor_args(args: &[String]) -> Result<DoctorMode, String> {
    let mut mode = DoctorMode::Full;
    for arg in args {
        match arg.as_str() {
            "--status" => mode = DoctorMode::Status,
            "--json" => mode = DoctorMode::Json,
            "-h" | "--help" => return Ok(DoctorMode::Help),
            other => return Err(format!("doctor: unknown option {other}")),
        }
    }
    Ok(mode)
}

/// Classifies `IClipboard::getPrimaryClip` errors into legitimate non-plain clipboard items
/// (images, styled spans, content URIs) vs. genuine Android/One UI wire-format drift.
#[must_use]
pub fn classify_clipboard_probe_error(err: &BinderError) -> (ProbeState, String) {
    match err {
        BinderError::Protocol(msg)
            if matches!(
                *msg,
                "ClipData contains bitmap icon"
                    | "ClipData item has non-plain or empty mText"
                    | "ClipData has no items"
                    | "ClipDescription has no mime types"
            ) =>
        {
            (
                ProbeState::Ok,
                format!("wire header ok (current clip uses fallback: {msg})"),
            )
        }
        other => (ProbeState::Drift, format!("drift/error: {other}")),
    }
}

#[must_use]
pub fn evaluate_build_stamp(previous: Option<&str>, current: Option<&str>) -> StampStatus {
    let Some(cur) = current.filter(|s| !s.is_empty()) else {
        return StampStatus::Unavailable;
    };
    match previous.filter(|s| !s.is_empty()) {
        None => StampStatus::Initial,
        Some(prev) if prev == cur => StampStatus::Unchanged,
        Some(prev) => StampStatus::Updated {
            previous: prev.to_owned(),
        },
    }
}

fn read_android_prop(prop: &str) -> Option<String> {
    let out = Command::new("/system/bin/getprop")
        .arg(prop)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if val.is_empty() { None } else { Some(val) }
}

fn read_os_fingerprint() -> Option<String> {
    if let Some(fp) = read_android_prop("ro.build.fingerprint") {
        return Some(fp);
    }
    fs::read_to_string("/proc/version")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn stamp_file_path() -> Option<PathBuf> {
    if let Ok(cache) = env::var("XDG_CACHE_HOME")
        && !cache.is_empty()
    {
        return Some(PathBuf::from(cache).join("termux-api-rs/build.stamp"));
    }
    let home = env::var("HOME").ok()?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".cache/termux-api-rs/build.stamp"))
}

fn bash_builtin_installed() -> bool {
    let Ok(home) = env::var("HOME") else {
        return false;
    };
    PathBuf::from(home)
        .join(".local/lib/libtermux_api_bash.so")
        .is_file()
}

fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn probe_service(
    client: &BinderClient,
    service: &str,
    expected_iface: &str,
) -> (ProbeResult, Option<ServiceHandle>) {
    let ts = Instant::now();
    let probe_name = match service {
        "activity" => "service_activity",
        "clipboard" => "service_clipboard",
        _ => "service_power",
    };
    let Ok(handle) = client.check_service(service) else {
        let detail = client.check_service(service).err().map_or_else(
            || "checkService failed".to_owned(),
            |e| format!("checkService failed: {e}"),
        );
        return (
            ProbeResult {
                name: probe_name,
                state: ProbeState::Drift,
                elapsed_us: elapsed_us(ts),
                detail,
            },
            None,
        );
    };

    let ping_res = client.ping(handle);
    let iface_res = client.interface_descriptor(handle);
    let (state, detail) = match (ping_res, iface_res) {
        (Ok(()), Ok(iface)) if iface == expected_iface => (ProbeState::Ok, iface),
        (Ok(()), Ok(iface)) => (
            ProbeState::Drift,
            format!("interface mismatch: got {iface:?}, expected {expected_iface:?}"),
        ),
        (Err(err), _) => (ProbeState::Drift, format!("ping failed: {err}")),
        (_, Err(err)) => (ProbeState::Drift, format!("interface query failed: {err}")),
    };
    let keep = if service == "clipboard" && state == ProbeState::Ok {
        Some(handle)
    } else {
        client.release_handle(handle);
        None
    };
    (
        ProbeResult {
            name: probe_name,
            state,
            elapsed_us: elapsed_us(ts),
            detail,
        },
        keep,
    )
}

fn probe_clipboard(client: &BinderClient, handle: ServiceHandle) -> ProbeResult {
    let tc = Instant::now();
    let uid = termux_ipc::resolve_user_id().parse::<i32>().unwrap_or(0);
    let (state, detail) = match client.get_primary_clip_text(handle, TERMUX_PACKAGE, uid) {
        Ok(Some(text)) => (
            ProbeState::Ok,
            format!("getPrimaryClip decoded {} bytes", text.len()),
        ),
        Ok(None) => (
            ProbeState::Ok,
            "getPrimaryClip decoded empty clip".to_owned(),
        ),
        Err(err) => classify_clipboard_probe_error(&err),
    };
    client.release_handle(handle);
    ProbeResult {
        name: "iclipboard_read",
        state,
        elapsed_us: elapsed_us(tc),
        detail,
    }
}

fn probe_power() -> ProbeResult {
    let tp = Instant::now();
    let (state, detail) = match termux_binder::wake_lock_acquire(DOCTOR_WAKE_TAG, TERMUX_PACKAGE) {
        Ok(()) => match termux_binder::wake_lock_release() {
            Ok(()) => (
                ProbeState::Ok,
                "acquireWakeLock + releaseWakeLock verified".to_owned(),
            ),
            Err(err) => (ProbeState::Drift, format!("releaseWakeLock failed: {err}")),
        },
        Err(err) => (ProbeState::Drift, format!("acquireWakeLock failed: {err}")),
    };
    ProbeResult {
        name: "ipower_wakelock",
        state,
        elapsed_us: elapsed_us(tp),
        detail,
    }
}

fn run_probes() -> Vec<ProbeResult> {
    let mut results = Vec::with_capacity(6);
    let t0 = Instant::now();
    let client = match BinderClient::open() {
        Ok(c) => {
            results.push(ProbeResult {
                name: "binder_open",
                state: ProbeState::Ok,
                elapsed_us: elapsed_us(t0),
                detail: "/dev/binder v8 mmap ready".to_owned(),
            });
            c
        }
        Err(err) => {
            results.push(ProbeResult {
                name: "binder_open",
                state: ProbeState::Drift,
                elapsed_us: elapsed_us(t0),
                detail: format!("{err}"),
            });
            return results;
        }
    };

    let mut clipboard_handle = None;
    for &(service, expected_iface) in EXPECTED_SERVICES {
        let (res, kept) = probe_service(&client, service, expected_iface);
        if kept.is_some() {
            clipboard_handle = kept;
        }
        results.push(res);
    }
    if let Some(handle) = clipboard_handle {
        results.push(probe_clipboard(&client, handle));
    }
    results.push(probe_power());
    results
}

fn use_color() -> bool {
    io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none()
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

fn update_stamp_if_healthy(all_ok: bool, fingerprint: Option<&str>) -> StampStatus {
    let stamp_path = stamp_file_path();
    let previous = stamp_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| s.trim().to_owned());
    let status = evaluate_build_stamp(previous.as_deref(), fingerprint);

    if all_ok
        && let (Some(path), Some(cur)) = (stamp_path, fingerprint)
        && matches!(status, StampStatus::Initial | StampStatus::Updated { .. })
        && let Some(parent) = path.parent()
    {
        let _ = fs::create_dir_all(parent);
        let _ = fs::write(path, format!("{cur}\n"));
    }
    status
}

fn print_status(all_ok: bool, failed: &[&ProbeResult], stamp: &StampStatus) {
    let color = use_color();
    if all_ok {
        let suffix = match stamp {
            StampStatus::Updated { .. } => " · OS-Update verifiziert",
            _ => "",
        };
        if color {
            println!(
                "\x1b[32m✓ termux-api-rs: binder ok (IClipboard + IPowerManager{suffix})\x1b[0m"
            );
        } else {
            println!("✓ termux-api-rs: binder ok (IClipboard + IPowerManager{suffix})");
        }
        return;
    }

    let names: Vec<&str> = failed.iter().map(|p| p.name).collect();
    let os_note = match stamp {
        StampStatus::Updated { .. } => " nach OS-Update",
        _ => "",
    };
    if color {
        println!(
            "\x1b[33m⚠ termux-api-rs: {} Drift{os_note} (Fallback aktiv) — 'termux-api-rs doctor'\x1b[0m",
            names.join(",")
        );
    } else {
        println!(
            "⚠ termux-api-rs: {} Drift{os_note} (Fallback aktiv) — 'termux-api-rs doctor'",
            names.join(",")
        );
    }
}

fn print_json(
    all_ok: bool,
    total_us: u64,
    fingerprint: Option<&str>,
    stamp: &StampStatus,
    probes: &[ProbeResult],
) {
    let fp_json =
        fingerprint.map_or_else(|| "null".to_owned(), |s| format!("\"{}\"", json_escape(s)));
    let stamp_str = match stamp {
        StampStatus::Initial => "initial",
        StampStatus::Unchanged => "unchanged",
        StampStatus::Updated { .. } => "updated",
        StampStatus::Unavailable => "unavailable",
    };
    let mut items = Vec::with_capacity(probes.len());
    for p in probes {
        let st = if p.state == ProbeState::Ok {
            "ok"
        } else {
            "drift"
        };
        items.push(format!(
            "{{\"name\":\"{}\",\"status\":\"{st}\",\"elapsed_us\":{},\"detail\":\"{}\"}}",
            p.name,
            p.elapsed_us,
            json_escape(&p.detail)
        ));
    }
    println!(
        "{{\"ok\":{all_ok},\"total_us\":{total_us},\"fingerprint\":{fp_json},\"stamp\":\"{stamp_str}\",\"bash_builtin\":{},\"probes\":[{}]}}",
        bash_builtin_installed(),
        items.join(",")
    );
}

fn print_full(
    total_us: u64,
    fingerprint: Option<&str>,
    stamp: &StampStatus,
    probes: &[ProbeResult],
) {
    let patch = read_android_prop("ro.build.version.security_patch")
        .unwrap_or_else(|| "unknown".to_owned());
    let fp = fingerprint.unwrap_or("unknown");
    let stamp_label = match stamp {
        StampStatus::Initial => "initial (baseline saved)".to_owned(),
        StampStatus::Unchanged => "unchanged".to_owned(),
        StampStatus::Updated { previous } => format!("OS UPDATED (was: {previous})"),
        StampStatus::Unavailable => "unavailable".to_owned(),
    };
    println!(
        "termux-api-rs {} doctor ({total_us} us total)",
        env!("CARGO_PKG_VERSION")
    );
    println!("  os.fingerprint : {fp}");
    println!("  security.patch : {patch}");
    println!("  build.stamp    : {stamp_label}");
    println!(
        "  bash.builtin   : {}",
        if bash_builtin_installed() {
            "installed (~/.local/lib/libtermux_api_bash.so)"
        } else {
            "not installed"
        }
    );
    println!("  probes:");
    for p in probes {
        let icon = if p.state == ProbeState::Ok {
            "✓"
        } else {
            "✗"
        };
        println!(
            "    {icon} {:<18} {:>5} us  {}",
            p.name, p.elapsed_us, p.detail
        );
    }
}

pub fn run_doctor(args: &[String]) -> ExitCode {
    let mode = match parse_doctor_args(args) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("{err}\nUsage: termux-api-rs doctor [--status | --json]");
            return ExitCode::from(2);
        }
    };

    if mode == DoctorMode::Help {
        println!(
            "Usage: termux-api-rs doctor [--status | --json]\nVerify Android /dev/binder AIDL compatibility and detect OS update drift."
        );
        return ExitCode::SUCCESS;
    }

    let total_start = Instant::now();
    let probes = run_probes();
    let all_ok = probes.iter().all(|p| p.state == ProbeState::Ok);
    let failed: Vec<&ProbeResult> = probes
        .iter()
        .filter(|p| p.state != ProbeState::Ok)
        .collect();
    let fingerprint = read_os_fingerprint();
    let stamp = update_stamp_if_healthy(all_ok, fingerprint.as_deref());
    let total_us = elapsed_us(total_start);

    match mode {
        DoctorMode::Help => unreachable!(),
        DoctorMode::Status => print_status(all_ok, &failed, &stamp),
        DoctorMode::Json => print_json(all_ok, total_us, fingerprint.as_deref(), &stamp, &probes),
        DoctorMode::Full => print_full(total_us, fingerprint.as_deref(), &stamp, &probes),
    }

    if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DoctorMode, ProbeState, StampStatus, classify_clipboard_probe_error, evaluate_build_stamp,
        json_escape, parse_doctor_args,
    };
    use termux_binder::BinderError;

    #[test]
    fn doctor_arg_parser_handles_modes_and_rejects_unknown_flags() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        assert_eq!(parse_doctor_args(&s(&[])).ok(), Some(DoctorMode::Full));
        assert_eq!(
            parse_doctor_args(&s(&["--status"])).ok(),
            Some(DoctorMode::Status)
        );
        assert_eq!(
            parse_doctor_args(&s(&["--json"])).ok(),
            Some(DoctorMode::Json)
        );
        assert_eq!(parse_doctor_args(&s(&["-h"])).ok(), Some(DoctorMode::Help));
        assert!(parse_doctor_args(&s(&["--bogus"])).is_err());
    }

    #[test]
    fn clipboard_probe_distinguishes_rich_items_from_wire_drift() {
        let (st, _) =
            classify_clipboard_probe_error(&BinderError::Protocol("ClipData contains bitmap icon"));
        assert_eq!(st, ProbeState::Ok);

        let (st2, _) = classify_clipboard_probe_error(&BinderError::Protocol(
            "unexpected BaseBundle trailing flag",
        ));
        assert_eq!(st2, ProbeState::Drift);

        let (st3, _) = classify_clipboard_probe_error(&BinderError::RemoteException(-1));
        assert_eq!(st3, ProbeState::Drift);
    }

    #[test]
    fn build_stamp_detects_os_updates() {
        assert_eq!(
            evaluate_build_stamp(None, Some("fp-1")),
            StampStatus::Initial
        );
        assert_eq!(
            evaluate_build_stamp(Some("fp-1"), Some("fp-1")),
            StampStatus::Unchanged
        );
        assert_eq!(
            evaluate_build_stamp(Some("fp-1"), Some("fp-2")),
            StampStatus::Updated {
                previous: "fp-1".to_owned()
            }
        );
        assert_eq!(
            evaluate_build_stamp(Some("fp-1"), None),
            StampStatus::Unavailable
        );
    }

    #[test]
    fn json_escape_handles_quotes_slashes_and_newlines() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }
}
