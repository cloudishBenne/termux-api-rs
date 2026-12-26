mod bench;
mod install;
mod tooling;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use tooling::{DeployDest, DeployTarget};

const RELEASE_PACKAGES: &[&str] = &["termux-api-rs"];
const ANDROID_CLIPPY_PACKAGES: &[&str] = &["termux-binder", "termux-ipc", "termux-api-rs"];

fn run(mut command: Command) -> Result<(), String> {
    let display = format!("{command:?}");
    let status = command
        .status()
        .map_err(|error| format!("failed to start {display}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("command failed ({status}): {display}"))
    }
}

fn command_output(mut command: Command) -> Result<Vec<u8>, String> {
    let display = format!("{command:?}");
    let output = command
        .output()
        .map_err(|error| format!("failed to start {display}: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!("command failed ({}): {display}", output.status))
    }
}

fn repository_root() -> Result<PathBuf, String> {
    let mut command = Command::new("git");
    command.args(["rev-parse", "--show-toplevel"]);
    let stdout = command_output(command)?;
    let root = String::from_utf8(stdout)
        .map_err(|error| format!("git returned a non-UTF-8 repository path: {error}"))?;
    Ok(PathBuf::from(root.trim()))
}

fn tracked_files(root: &Path) -> Result<Vec<String>, String> {
    let mut command = Command::new("git");
    command.current_dir(root).args(["ls-files", "-z"]);
    let stdout = command_output(command)?;
    let paths = String::from_utf8(stdout)
        .map_err(|error| format!("git returned a non-UTF-8 tracked path: {error}"))?;

    Ok(paths
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect())
}

fn forbidden_tracked_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(lower.as_str());
    let extension = Path::new(&lower)
        .extension()
        .and_then(|value| value.to_str());

    lower.ends_with(".local.toml")
        || name == ".env"
        || (name.starts_with(".env.") && name != ".env.example")
        || lower.starts_with(".ssh/")
        || lower.contains("/.ssh/")
        || lower.starts_with(".gnupg/")
        || lower.contains("/.gnupg/")
        || matches!(name, "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519")
        || matches!(extension, Some("pem" | "p12" | "pfx" | "key"))
}

fn contains_private_key_material(bytes: &[u8]) -> bool {
    let markers = [
        ["-----BEGIN OPENSSH ", "PRIVATE KEY-----"].concat(),
        ["-----BEGIN ", "PRIVATE KEY-----"].concat(),
        ["-----BEGIN RSA ", "PRIVATE KEY-----"].concat(),
        ["-----BEGIN DSA ", "PRIVATE KEY-----"].concat(),
        ["-----BEGIN EC ", "PRIVATE KEY-----"].concat(),
        ["-----BEGIN ENCRYPTED ", "PRIVATE KEY-----"].concat(),
        ["-----BEGIN PGP ", "PRIVATE KEY BLOCK-----"].concat(),
    ];

    markers.iter().any(|marker| {
        bytes
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
    })
}

fn is_markdown_link_guarded_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    matches!(
        Path::new(&lower)
            .extension()
            .and_then(|value| value.to_str()),
        Some("toml" | "rs" | "svg")
    )
}

fn contains_markdown_link_artifact(bytes: &[u8]) -> bool {
    let marker = ["]", "(http"].concat();
    bytes
        .windows(marker.len())
        .any(|window| window == marker.as_bytes())
}

fn check_public_repository_boundary(root: &Path) -> Result<(), String> {
    let mut violations = Vec::new();
    for path in tracked_files(root)? {
        if forbidden_tracked_path(&path) {
            violations.push(format!("forbidden tracked path: {path}"));
            continue;
        }
        let bytes = fs::read(root.join(&path))
            .map_err(|error| format!("failed to inspect tracked file {path}: {error}"))?;
        if contains_private_key_material(&bytes) {
            violations.push(format!(
                "private-key material marker in tracked file: {path}"
            ));
        }
        if is_markdown_link_guarded_file(&path) && contains_markdown_link_artifact(&bytes) {
            violations.push(format!(
                "corrupted Markdown-link artifact in tracked file: {path}"
            ));
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "public repository boundary violation(s):\n  {}",
            violations.join("\n  ")
        ))
    }
}

fn check() -> Result<(), String> {
    let root = repository_root()?;
    check_public_repository_boundary(&root)?;

    let mut fmt = Command::new("cargo");
    fmt.args(["fmt", "--all", "--", "--check"]);
    run(fmt)?;

    let mut clippy = Command::new("cargo");
    clippy.args([
        "clippy",
        "--workspace",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ]);
    run(clippy)?;

    let mut test = Command::new("cargo");
    test.args(["test", "--workspace"]);
    run(test)
}

fn parse_deploy_args(args: &[String]) -> Result<(DeployDest, DeployTarget), String> {
    let mut iter = args.iter();
    let mut dest: Option<DeployDest> = None;
    let mut target: Option<DeployTarget> = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--local" => {
                if dest.is_some() {
                    return Err("specify only one of --local or --ssh <host>".to_owned());
                }
                dest = Some(DeployDest::Local);
            }
            "--ssh" => {
                if dest.is_some() {
                    return Err("specify only one of --local or --ssh <host>".to_owned());
                }
                let host = iter
                    .next()
                    .ok_or_else(|| "--ssh requires a host argument".to_owned())?;
                tooling::validate_ssh_host(host)?;
                dest = Some(DeployDest::Ssh(host.clone()));
            }
            "--target" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--target requires native, x86-64-v2, or android".to_owned())?;
                target = Some(DeployTarget::parse(raw)?);
            }
            other => return Err(format!("unknown deploy argument: {other}")),
        }
    }

    let dest = dest.ok_or_else(|| "deploy requires --local or --ssh <host>".to_owned())?;
    let target = match (&dest, target) {
        (_, Some(t)) => t,
        (DeployDest::Local, None) => DeployTarget::Native,
        (DeployDest::Ssh(_), None) => {
            return Err(
                "deploy --ssh requires explicit --target <native|x86-64-v2|android>".to_owned(),
            );
        }
    };
    Ok((dest, target))
}

fn usage() {
    eprintln!(
        "usage:\n  cargo xtask check\n  cargo xtask android-clippy\n  cargo xtask android-build\n  cargo xtask android-bash-builtin\n  cargo xtask deploy-bash --ssh <host>\n  cargo xtask deploy --local [--target native|x86-64-v2]\n  cargo xtask deploy --ssh <host> --target <native|x86-64-v2|android>\n  cargo xtask install [--bin-dir <dir>] [--binary <path>] [--dry-run] [--uninstall] [--force-applet <name>]\n  cargo xtask bench [--mode cli|builtin|all] [--runs <n>] [--warmup <n>] [--binary <path>] [--builtin <so>] [--markdown | --json]\n  cargo xtask deps-check [--strict]"
    );
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let result = match args.next().as_deref() {
        Some("check") if args.next().is_none() => check(),
        Some("android-clippy") if args.next().is_none() => repository_root()
            .and_then(|root| tooling::android_clippy(&root, ANDROID_CLIPPY_PACKAGES)),
        Some("android-build") if args.next().is_none() => repository_root()
            .and_then(|root| tooling::android_build(&root, RELEASE_PACKAGES).map(|_| ())),
        Some("android-bash-builtin") if args.next().is_none() => {
            repository_root().and_then(|root| tooling::android_bash_builtin(&root).map(|_| ()))
        }
        Some("deploy-bash") => {
            let rest: Vec<String> = args.collect();
            match rest.as_slice() {
                [flag, host] if flag == "--ssh" => {
                    repository_root().and_then(|root| tooling::deploy_bash_ssh(&root, host))
                }
                _ => {
                    usage();
                    return ExitCode::from(2);
                }
            }
        }
        Some("deploy") => repository_root().and_then(|root| {
            let rest: Vec<String> = args.collect();
            let (dest, target) = parse_deploy_args(&rest)?;
            tooling::deploy(&root, RELEASE_PACKAGES, &dest, target)
        }),
        Some("install") => {
            let rest: Vec<String> = args.collect();
            install::run_install(&rest)
        }
        Some("bench") => repository_root().and_then(|root| {
            let rest: Vec<String> = args.collect();
            bench::run_bench(&root, &rest)
        }),
        Some("deps-check") => {
            let strict = match args.next().as_deref() {
                None => false,
                Some("--strict") if args.next().is_none() => true,
                _ => {
                    usage();
                    return ExitCode::from(2);
                }
            };
            repository_root().and_then(|root| tooling::deps_check(&root, strict))
        }
        _ => {
            usage();
            return ExitCode::from(2);
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DeployDest, DeployTarget, contains_markdown_link_artifact, contains_private_key_material,
        forbidden_tracked_path, is_markdown_link_guarded_file, parse_deploy_args,
    };

    #[test]
    fn public_boundary_checks_block_secrets() {
        assert!(forbidden_tracked_path(".env"));
        assert!(forbidden_tracked_path(".ssh/id_ed25519"));
        assert!(!forbidden_tracked_path(".env.example"));
        assert!(contains_private_key_material(
            ["-----BEGIN OPENSSH ", "PRIVATE KEY-----"]
                .concat()
                .as_bytes()
        ));
    }

    #[test]
    fn deploy_requires_explicit_target_for_ssh() {
        assert!(parse_deploy_args(&["--ssh".to_owned(), "phone".to_owned()]).is_err());
        assert_eq!(
            parse_deploy_args(&[
                "--ssh".to_owned(),
                "phone".to_owned(),
                "--target".to_owned(),
                "android".to_owned(),
            ])
            .ok(),
            Some((DeployDest::Ssh("phone".to_owned()), DeployTarget::Android))
        );
    }

    #[test]
    fn markdown_link_guard_blocks_corrupted_code_and_config_files() {
        let corrupted = ["[repo]", "(https://example.invalid)"].concat();
        assert!(is_markdown_link_guarded_file("Cargo.toml"));
        assert!(is_markdown_link_guarded_file(
            "crates/termux-ipc/src/lib.rs"
        ));
        assert!(is_markdown_link_guarded_file("assets/logo.svg"));
        assert!(!is_markdown_link_guarded_file("README.md"));
        assert!(contains_markdown_link_artifact(corrupted.as_bytes()));
        assert!(!contains_markdown_link_artifact(b"https://example.invalid"));
    }
}
