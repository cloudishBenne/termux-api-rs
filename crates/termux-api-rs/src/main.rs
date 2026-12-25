mod applets;
mod doctor;
mod k1;

use std::env;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use termux_ipc::{
    DEFAULT_TIMEOUT, IpcError, RuntimeProfile, clipboard_get, clipboard_set,
    resolve_runtime_profile, start_service, start_view,
};

const TERMUX_USR_BIN: &str = "/data/data/com.termux/files/usr/bin";

pub(crate) const APPLETS: &[&str] = &[
    "termux-audio-info",
    "termux-battery-status",
    "termux-brightness",
    "termux-clipboard-get",
    "termux-clipboard-set",
    "termux-dialog",
    "termux-fingerprint",
    "termux-job-scheduler",
    "termux-keystore",
    "termux-location",
    "termux-media-scan",
    "termux-notification",
    "termux-notification-channel",
    "termux-notification-remove",
    "termux-open-url",
    "termux-saf-create",
    "termux-saf-dirs",
    "termux-saf-ls",
    "termux-saf-managedir",
    "termux-saf-mkdir",
    "termux-saf-read",
    "termux-saf-rm",
    "termux-saf-stat",
    "termux-saf-write",
    "termux-sensor",
    "termux-share",
    "termux-storage-get",
    "termux-toast",
    "termux-torch",
    "termux-tts-engines",
    "termux-tts-speak",
    "termux-usb",
    "termux-vibrate",
    "termux-volume",
    "termux-wake-lock",
    "termux-wake-unlock",
    "termux-wifi-connectioninfo",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppletError {
    pub code: u8,
    pub message: String,
}

impl AppletError {
    #[must_use]
    pub fn fail(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn with_code(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GetoptsResult<'a> {
    Help,
    Positional(&'a [String]),
}

/// Mirrors POSIX `while getopts :h option` used by upstream Termux shell scripts.
pub(crate) fn parse_getopts_h<'a>(
    applet: &str,
    args: &'a [String],
) -> Result<GetoptsResult<'a>, String> {
    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            return Ok(GetoptsResult::Positional(&args[idx + 1..]));
        }
        if !arg.starts_with('-') || arg == "-" {
            return Ok(GetoptsResult::Positional(&args[idx..]));
        }
        if let Some(ch) = arg[1..].chars().next() {
            if ch == 'h' {
                return Ok(GetoptsResult::Help);
            }
            return Err(format!("{applet}: illegal option -{ch}"));
        }
        idx += 1;
    }
    Ok(GetoptsResult::Positional(&args[idx..]))
}

#[must_use]
fn resolve_applet<'a>(argv0: &'a str, first_arg: Option<&'a str>) -> Option<(&'a str, bool)> {
    let base = Path::new(argv0)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(argv0);
    if APPLETS.contains(&base) {
        return Some((base, false));
    }
    if let Some(sub) = first_arg
        && APPLETS.contains(&sub)
    {
        return Some((sub, true));
    }
    None
}

pub(crate) fn fallback_stock(
    applet: &str,
    args: &[String],
    stdin_bytes: Option<&[u8]>,
    transport_err: &IpcError,
) -> Result<(), AppletError> {
    if resolve_runtime_profile() == RuntimeProfile::TermuxRs {
        return Err(AppletError::fail(format!("{applet}: {transport_err}")));
    }
    let stock = format!("{TERMUX_USR_BIN}/{applet}");
    if let Some(bytes) = stdin_bytes {
        let mut child = Command::new(&stock)
            .args(args)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| AppletError::fail(format!("fallback {stock} failed to start: {err}")))?;
        if let Some(mut child_stdin) = child.stdin.take() {
            child_stdin.write_all(bytes).map_err(|err| {
                AppletError::fail(format!("fallback {stock} stdin write failed: {err}"))
            })?;
        }
        let status = child
            .wait()
            .map_err(|err| AppletError::fail(format!("fallback {stock} wait failed: {err}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(AppletError::fail(format!(
                "fallback {stock} exited with {status}"
            )))
        }
    } else {
        let status = Command::new(&stock)
            .args(args)
            .status()
            .map_err(|err| AppletError::fail(format!("fallback {stock} failed to start: {err}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(AppletError::fail(format!(
                "fallback {stock} exited with {status}"
            )))
        }
    }
}

fn run_clipboard_get(args: &[String]) -> Result<(), AppletError> {
    let positional =
        match parse_getopts_h("termux-clipboard-get", args).map_err(AppletError::fail)? {
            GetoptsResult::Help => {
                println!("Usage: termux-clipboard-get\nGet the system clipboard text.");
                return Ok(());
            }
            GetoptsResult::Positional(pos) => pos,
        };
    if !positional.is_empty() {
        return Err(AppletError::fail(
            "termux-clipboard-get: too many arguments",
        ));
    }
    match clipboard_get() {
        Ok(bytes) => io::stdout()
            .write_all(&bytes)
            .map_err(|err| AppletError::fail(format!("stdout write failed: {err}"))),
        Err(err) => fallback_stock("termux-clipboard-get", args, None, &err),
    }
}

fn run_clipboard_set(args: &[String]) -> Result<(), AppletError> {
    let positional = match parse_getopts_h("termux-clipboard-set", args)
        .map_err(AppletError::fail)?
    {
        GetoptsResult::Help => {
            println!(
                "Usage: termux-clipboard-set [text]\nSet the system clipboard text. The text to set is either supplied as arguments or read from stdin if no arguments are given."
            );
            return Ok(());
        }
        GetoptsResult::Positional(pos) => pos,
    };

    let (payload, from_stdin) = if positional.is_empty() {
        let mut buf = Vec::new();
        io::stdin()
            .read_to_end(&mut buf)
            .map_err(|err| AppletError::fail(format!("stdin read failed: {err}")))?;
        (buf, true)
    } else {
        (positional.join(" ").into_bytes(), false)
    };

    match clipboard_set(&payload) {
        Ok(()) => Ok(()),
        Err(err) => fallback_stock(
            "termux-clipboard-set",
            args,
            from_stdin.then_some(payload.as_slice()),
            &err,
        ),
    }
}

fn run_wake(applet: &str, action: &str, args: &[String]) -> Result<(), AppletError> {
    if !args.is_empty() {
        let desc = if applet == "termux-wake-lock" {
            "Acquire the Termux wake lock to prevent the CPU from sleeping."
        } else {
            "Release the Termux wake lock to allow the CPU to sleep."
        };
        return Err(AppletError::fail(format!("usage: {applet}\n{desc}")));
    }
    match start_service(action, DEFAULT_TIMEOUT) {
        Ok(()) => Ok(()),
        Err(err) => fallback_stock(applet, args, None, &err),
    }
}

fn run_open_url(args: &[String]) -> Result<(), AppletError> {
    if args.len() != 1 && args.len() != 2 {
        return Err(AppletError::fail(
            "usage: termux-open-url <url> [app_package_or_component]\nOpen an URL for viewing.",
        ));
    }
    let url = &args[0];
    let component = args.get(1).map(String::as_str);
    match start_view(url, component, DEFAULT_TIMEOUT) {
        Ok(()) => Ok(()),
        Err(err @ IpcError::InvalidInput(_)) => {
            Err(AppletError::fail(format!("termux-open-url: {err}")))
        }
        Err(err) => fallback_stock("termux-open-url", args, None, &err),
    }
}

fn print_usage() {
    println!(
        "termux-api-rs {}\n\nUsage:\n  termux-api-rs <applet> [args...]\n  termux-api-rs doctor [--status | --json]\n  termux-api-rs --list\n\nSupported multi-call applets:",
        env!("CARGO_PKG_VERSION")
    );
    for applet in APPLETS {
        println!("  {applet}");
    }
}

fn dispatch_applet(applet: &str, args: &[String]) -> Result<(), AppletError> {
    match applet {
        "termux-audio-info" => k1::run_audio_info(args),
        "termux-battery-status" => k1::run_battery_status(args),
        "termux-brightness" => applets::run_brightness(args),
        "termux-clipboard-get" => run_clipboard_get(args),
        "termux-clipboard-set" => run_clipboard_set(args),
        "termux-dialog" => k1::run_dialog(args),
        "termux-fingerprint" => k1::run_fingerprint(args),
        "termux-job-scheduler" => k1::run_job_scheduler(args),
        "termux-keystore" => k1::run_keystore(args),
        "termux-location" => k1::run_location(args),
        "termux-media-scan" => k1::run_media_scan(args),
        "termux-notification" => applets::run_notification(args),
        "termux-notification-channel" => k1::run_notification_channel(args),
        "termux-notification-remove" => k1::run_notification_remove(args),
        "termux-open-url" => run_open_url(args),
        "termux-saf-create" => k1::run_saf_create(args),
        "termux-saf-dirs" => k1::run_saf_dirs(args),
        "termux-saf-ls" => k1::run_saf_ls(args),
        "termux-saf-managedir" => k1::run_saf_managedir(args),
        "termux-saf-mkdir" => k1::run_saf_mkdir(args),
        "termux-saf-read" => k1::run_saf_read(args),
        "termux-saf-rm" => k1::run_saf_rm(args),
        "termux-saf-stat" => k1::run_saf_stat(args),
        "termux-saf-write" => k1::run_saf_write(args),
        "termux-sensor" => k1::run_sensor(args),
        "termux-share" => k1::run_share(args),
        "termux-storage-get" => k1::run_storage_get(args),
        "termux-toast" => applets::run_toast(args),
        "termux-torch" => k1::run_torch(args),
        "termux-tts-engines" => applets::run_tts_engines(args),
        "termux-tts-speak" => applets::run_tts_speak(args),
        "termux-usb" => k1::run_usb(args),
        "termux-vibrate" => applets::run_vibrate(args),
        "termux-volume" => applets::run_volume(args),
        "termux-wake-lock" => run_wake("termux-wake-lock", "com.termux.service_wake_lock", args),
        "termux-wake-unlock" => {
            run_wake("termux-wake-unlock", "com.termux.service_wake_unlock", args)
        }
        "termux-wifi-connectioninfo" => k1::run_wifi_connectioninfo(args),
        _ => Err(AppletError::fail(format!("unknown applet: {applet}"))),
    }
}

fn main() -> ExitCode {
    let raw: Vec<String> = env::args().collect();
    let argv0 = raw.first().map_or("termux-api-rs", String::as_str);
    let first = raw.get(1).map(String::as_str);

    if let Some((applet, consumed_subcommand)) = resolve_applet(argv0, first) {
        let start = if consumed_subcommand { 2 } else { 1 };
        let args = &raw[start..];
        return match dispatch_applet(applet, args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                if !err.message.is_empty() {
                    eprintln!("{}", err.message);
                }
                ExitCode::from(err.code)
            }
        };
    }

    match first {
        Some("--version" | "-V") => {
            println!("termux-api-rs {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("doctor") => doctor::run_doctor(&raw[2..]),
        Some("--list") => {
            for applet in APPLETS {
                println!("{applet}");
            }
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") | None => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown subcommand or applet: {other}");
            print_usage();
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{APPLETS, GetoptsResult, parse_getopts_h, resolve_applet, run_open_url};

    #[test]
    fn resolves_multicall_symlink_and_subcommand_forms() {
        assert_eq!(
            resolve_applet("/home/user/.local/bin/termux-clipboard-get", None),
            Some(("termux-clipboard-get", false))
        );
        assert_eq!(
            resolve_applet("termux-api-rs", Some("termux-wake-lock")),
            Some(("termux-wake-lock", true))
        );
        assert_eq!(
            resolve_applet(
                "/data/data/dev.cloudish.termuxrs/files/usr/bin/termux-torch",
                None
            ),
            Some(("termux-torch", false))
        );
        assert_eq!(resolve_applet("termux-api-rs", Some("--list")), None);
        let mut sorted = APPLETS.to_vec();
        sorted.sort_unstable();
        assert_eq!(APPLETS, sorted.as_slice());
    }

    #[test]
    fn getopts_h_matches_upstream_termux_scripts() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();

        assert_eq!(
            parse_getopts_h("termux-clipboard-get", &s(&["-h"])).ok(),
            Some(GetoptsResult::Help)
        );
        assert_eq!(
            parse_getopts_h("termux-clipboard-set", &s(&["--", "-h"])).ok(),
            Some(GetoptsResult::Positional(&s(&["-h"])))
        );
        assert_eq!(
            parse_getopts_h("termux-clipboard-set", &s(&["hello", "-x"])).ok(),
            Some(GetoptsResult::Positional(&s(&["hello", "-x"])))
        );
        assert!(parse_getopts_h("termux-clipboard-get", &s(&["-x"])).is_err());
        assert!(parse_getopts_h("termux-clipboard-get", &s(&["--help"])).is_err());
    }

    #[test]
    fn open_url_rejects_invalid_component_without_stock_fallback() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();

        for invalid in [
            "--grant-read-uri-permission",
            "-n",
            "com.example bad",
            "com.example\nfoo",
            "com.example\0",
        ] {
            let err = run_open_url(&s(&["https://example.invalid", invalid]))
                .expect_err("invalid component must fail");
            assert_eq!(err.code, 1);
            assert!(
                err.message.contains("invalid input"),
                "expected validation error without fallback for {invalid:?}, got: {}",
                err.message
            );
            assert!(
                !err.message.contains("fallback"),
                "must not fall back to stock termux-open-url for {invalid:?}, got: {}",
                err.message
            );
        }

        let usage_err = run_open_url(&[]).expect_err("0 args must return usage error");
        assert!(usage_err.message.contains("usage: termux-open-url"));
    }
}
