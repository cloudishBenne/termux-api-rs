mod doctor;

use std::env;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use termux_ipc::{
    DEFAULT_TIMEOUT, IpcError, clipboard_get, clipboard_set, start_service, start_view,
};

const TERMUX_USR_BIN: &str = "/data/data/com.termux/files/usr/bin";

const APPLETS: &[&str] = &[
    "termux-clipboard-get",
    "termux-clipboard-set",
    "termux-wake-lock",
    "termux-wake-unlock",
    "termux-open-url",
];

#[derive(Debug, PartialEq, Eq)]
enum GetoptsResult<'a> {
    Help,
    Positional(&'a [String]),
}

/// Mirrors POSIX `while getopts :h option` used by upstream Termux shell scripts.
fn parse_getopts_h<'a>(applet: &str, args: &'a [String]) -> Result<GetoptsResult<'a>, String> {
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

fn fallback_stock(applet: &str, args: &[String], stdin_bytes: Option<&[u8]>) -> Result<(), String> {
    let stock = format!("{TERMUX_USR_BIN}/{applet}");
    if let Some(bytes) = stdin_bytes {
        let mut child = Command::new(&stock)
            .args(args)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| format!("fallback {stock} failed to start: {err}"))?;
        if let Some(mut child_stdin) = child.stdin.take() {
            child_stdin
                .write_all(bytes)
                .map_err(|err| format!("fallback {stock} stdin write failed: {err}"))?;
        }
        let status = child
            .wait()
            .map_err(|err| format!("fallback {stock} wait failed: {err}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("fallback {stock} exited with {status}"))
        }
    } else {
        let status = Command::new(&stock)
            .args(args)
            .status()
            .map_err(|err| format!("fallback {stock} failed to start: {err}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("fallback {stock} exited with {status}"))
        }
    }
}

fn run_clipboard_get(args: &[String]) -> Result<(), String> {
    let positional = match parse_getopts_h("termux-clipboard-get", args)? {
        GetoptsResult::Help => {
            println!("Usage: termux-clipboard-get\nGet the system clipboard text.");
            return Ok(());
        }
        GetoptsResult::Positional(pos) => pos,
    };
    if !positional.is_empty() {
        return Err("termux-clipboard-get: too many arguments".to_owned());
    }
    match clipboard_get() {
        Ok(bytes) => {
            io::stdout()
                .write_all(&bytes)
                .map_err(|err| format!("stdout write failed: {err}"))?;
            Ok(())
        }
        Err(_) => fallback_stock("termux-clipboard-get", args, None),
    }
}

fn run_clipboard_set(args: &[String]) -> Result<(), String> {
    let positional = match parse_getopts_h("termux-clipboard-set", args)? {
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
            .map_err(|err| format!("stdin read failed: {err}"))?;
        (buf, true)
    } else {
        (positional.join(" ").into_bytes(), false)
    };

    match clipboard_set(&payload) {
        Ok(()) => Ok(()),
        Err(_) => fallback_stock(
            "termux-clipboard-set",
            args,
            from_stdin.then_some(payload.as_slice()),
        ),
    }
}

fn run_wake(applet: &str, action: &str, args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        let desc = if applet == "termux-wake-lock" {
            "Acquire the Termux wake lock to prevent the CPU from sleeping."
        } else {
            "Release the Termux wake lock to allow the CPU to sleep."
        };
        return Err(format!("usage: {applet}\n{desc}"));
    }
    match start_service(action, DEFAULT_TIMEOUT) {
        Ok(()) => Ok(()),
        Err(_) => fallback_stock(applet, args, None),
    }
}

fn run_open_url(args: &[String]) -> Result<(), String> {
    if args.len() != 1 && args.len() != 2 {
        return Err(
            "usage: termux-open-url <url> [app_package_or_component]\nOpen an URL for viewing."
                .to_owned(),
        );
    }
    let url = &args[0];
    let component = args.get(1).map(String::as_str);
    match start_view(url, component, DEFAULT_TIMEOUT) {
        Ok(()) => Ok(()),
        Err(err @ IpcError::InvalidInput(_)) => Err(format!("termux-open-url: {err}")),
        Err(_) => fallback_stock("termux-open-url", args, None),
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

fn main() -> ExitCode {
    let raw: Vec<String> = env::args().collect();
    let argv0 = raw.first().map_or("termux-api-rs", String::as_str);
    let first = raw.get(1).map(String::as_str);

    if let Some((applet, consumed_subcommand)) = resolve_applet(argv0, first) {
        let start = if consumed_subcommand { 2 } else { 1 };
        let args = &raw[start..];
        let res = match applet {
            "termux-clipboard-get" => run_clipboard_get(args),
            "termux-clipboard-set" => run_clipboard_set(args),
            "termux-wake-lock" => {
                run_wake("termux-wake-lock", "com.termux.service_wake_lock", args)
            }
            "termux-wake-unlock" => {
                run_wake("termux-wake-unlock", "com.termux.service_wake_unlock", args)
            }
            "termux-open-url" => run_open_url(args),
            _ => Err(format!("unknown applet: {applet}")),
        };
        return match res {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::FAILURE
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
    use super::{GetoptsResult, parse_getopts_h, resolve_applet, run_open_url};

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
        assert_eq!(resolve_applet("termux-api-rs", Some("--list")), None);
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
            assert!(
                err.contains("invalid input"),
                "expected validation error without fallback for {invalid:?}, got: {err}"
            );
            assert!(
                !err.contains("fallback"),
                "must not fall back to stock termux-open-url for {invalid:?}, got: {err}"
            );
        }

        let usage_err = run_open_url(&[]).expect_err("0 args must return usage error");
        assert!(usage_err.contains("usage: termux-open-url"));
    }
}
