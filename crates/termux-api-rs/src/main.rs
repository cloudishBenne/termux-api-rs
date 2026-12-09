use std::env;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode};

use termux_ipc::{ApiRequest, DEFAULT_TIMEOUT, invoke_api, start_service, start_view};

const TERMUX_USR_BIN: &str = "/data/data/com.termux/files/usr/bin";

const APPLETS: &[&str] = &[
    "termux-clipboard-get",
    "termux-clipboard-set",
    "termux-wake-lock",
    "termux-wake-unlock",
    "termux-open-url",
];

#[must_use]
fn resolve_applet<'a>(argv0: &'a str, first_arg: Option<&'a str>) -> Option<(&'a str, bool)> {
    let base = Path::new(argv0)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(argv0);
    if APPLETS.contains(&base) {
        return Some((base, false));
    }
    if let Some(sub) = first_arg {
        if APPLETS.contains(&sub) {
            return Some((sub, true));
        }
    }
    None
}

fn fallback_stock(applet: &str, args: &[String]) -> Result<(), String> {
    let stock = format!("{TERMUX_USR_BIN}/{applet}");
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

fn run_clipboard_get(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("Usage: termux-clipboard-get\nGet the system clipboard text.");
        return Ok(());
    }
    if !args.is_empty() {
        return Err("termux-clipboard-get: too many arguments".to_owned());
    }
    let req = ApiRequest::new("Clipboard");
    match invoke_api(&req) {
        Ok(bytes) => {
            io::stdout()
                .write_all(&bytes)
                .map_err(|err| format!("stdout write failed: {err}"))?;
            Ok(())
        }
        Err(_) => fallback_stock("termux-clipboard-get", args),
    }
}

fn run_clipboard_set(args: &[String]) -> Result<(), String> {
    if args.first().map(String::as_str) == Some("-h")
        || args.first().map(String::as_str) == Some("--help")
    {
        println!(
            "Usage: termux-clipboard-set [text]\nSet the system clipboard text from arguments or stdin."
        );
        return Ok(());
    }
    let payload = if args.is_empty() {
        let mut buf = Vec::new();
        io::stdin()
            .read_to_end(&mut buf)
            .map_err(|err| format!("stdin read failed: {err}"))?;
        buf
    } else {
        args.join(" ").into_bytes()
    };

    let req = ApiRequest::new("Clipboard")
        .extra_str("api_version", "2")
        .extra_bool("set", true)
        .stdin_payload(payload);
    match invoke_api(&req) {
        Ok(_) => Ok(()),
        Err(_) => fallback_stock("termux-clipboard-set", args),
    }
}

fn run_wake(applet: &str, action: &str, args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        return Err(format!("usage: {applet}"));
    }
    match start_service(action, DEFAULT_TIMEOUT) {
        Ok(()) => Ok(()),
        Err(_) => fallback_stock(applet, args),
    }
}

fn run_open_url(args: &[String]) -> Result<(), String> {
    if args.len() != 1 && args.len() != 2 {
        return Err("usage: termux-open-url <url> [app_package_or_component]".to_owned());
    }
    let url = &args[0];
    let component = args.get(1).map(String::as_str);
    match start_view(url, component, DEFAULT_TIMEOUT) {
        Ok(()) => Ok(()),
        Err(_) => fallback_stock("termux-open-url", args),
    }
}

fn print_usage() {
    println!(
        "termux-api-rs {}\n\nUsage:\n  termux-api-rs <applet> [args...]\n  termux-api-rs --list\n\nSupported multi-call applets:",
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
    use super::resolve_applet;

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
}
