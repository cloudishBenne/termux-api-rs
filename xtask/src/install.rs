use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
use std::os::unix::fs::symlink;

pub const DEFAULT_APPLETS: &[&str] = &[
    "termux-clipboard-get",
    "termux-clipboard-set",
    "termux-wake-lock",
    "termux-wake-unlock",
    "termux-open-url",
    "termux-toast",
    "termux-notification",
    "termux-tts-engines",
    "termux-tts-speak",
    "termux-vibrate",
    "termux-volume",
    "termux-brightness",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallConfig {
    pub bin_dir: PathBuf,
    pub binary: PathBuf,
    pub applets: Vec<String>,
    pub dry_run: bool,
    pub uninstall: bool,
    pub force_applets: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkOutcome {
    Created,
    Unchanged,
    ReplacedForced,
    Removed,
    Absent,
    SkippedProtected(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkReport {
    pub applet: String,
    pub path: PathBuf,
    pub outcome: LinkOutcome,
}

fn default_bin_dir() -> Result<PathBuf, String> {
    let home = env::var("HOME").map_err(|_| "HOME environment variable is not set".to_owned())?;
    if home.is_empty() {
        return Err("HOME environment variable is empty".to_owned());
    }
    Ok(PathBuf::from(home).join(".local/bin"))
}

pub fn validate_applet_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name == "termux-api-rs"
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(char::is_control)
    {
        return Err(format!("invalid applet name: {name:?}"));
    }
    Ok(())
}

pub fn discover_applets(binary: &Path) -> Vec<String> {
    if binary.is_file()
        && let Ok(out) = Command::new(binary).arg("--list").output()
        && out.status.success()
        && let Ok(text) = String::from_utf8(out.stdout)
    {
        let parsed: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && validate_applet_name(line).is_ok())
            .map(str::to_owned)
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    DEFAULT_APPLETS.iter().map(|s| (*s).to_owned()).collect()
}

pub fn parse_install_args(args: &[String]) -> Result<InstallConfig, String> {
    let mut bin_dir: Option<PathBuf> = None;
    let mut binary: Option<PathBuf> = None;
    let mut applets: Option<Vec<String>> = None;
    let mut dry_run = false;
    let mut uninstall = false;
    let mut force_applets = BTreeSet::new();

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--bin-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--bin-dir requires a directory path".to_owned())?;
                bin_dir = Some(PathBuf::from(val));
            }
            "--binary" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--binary requires a path to termux-api-rs".to_owned())?;
                binary = Some(PathBuf::from(val));
            }
            "--applets" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--applets requires a comma-separated list".to_owned())?;
                let list: Vec<String> = val
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if list.is_empty() {
                    return Err("--applets list must not be empty".to_owned());
                }
                applets = Some(list);
            }
            "--force-applet" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--force-applet requires an applet name".to_owned())?;
                validate_applet_name(val)?;
                force_applets.insert(val.clone());
            }
            "--dry-run" => dry_run = true,
            "--uninstall" => uninstall = true,
            other => return Err(format!("unknown install option: {other}")),
        }
    }

    let bin_dir = match bin_dir {
        Some(dir) => dir,
        None => default_bin_dir()?,
    };
    let binary = binary.unwrap_or_else(|| bin_dir.join("termux-api-rs"));
    let applets = applets.unwrap_or_else(|| discover_applets(&binary));
    for applet in &applets {
        validate_applet_name(applet)?;
    }

    Ok(InstallConfig {
        bin_dir,
        binary,
        applets,
        dry_run,
        uninstall,
        force_applets,
    })
}

fn preferred_link_target(bin_dir: &Path, binary: &Path) -> PathBuf {
    if binary.parent() == Some(bin_dir)
        && let Some(file_name) = binary.file_name()
    {
        return PathBuf::from(file_name);
    }
    binary.to_path_buf()
}

fn resolve_relative(base_dir: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        target.to_path_buf()
    } else {
        base_dir.join(target)
    }
}

fn symlink_points_to_binary(
    dst: &Path,
    bin_dir: &Path,
    expected_target: &Path,
    binary: &Path,
) -> bool {
    let Ok(raw_target) = fs::read_link(dst) else {
        return false;
    };
    if raw_target == expected_target {
        return true;
    }
    let resolved_link = resolve_relative(bin_dir, &raw_target);
    let resolved_binary = if binary.is_absolute() {
        binary.to_path_buf()
    } else {
        env::current_dir().map_or_else(|_| binary.to_path_buf(), |cwd| cwd.join(binary))
    };
    if resolved_link == resolved_binary || resolved_link == binary {
        return true;
    }
    if let (Ok(canon_link), Ok(canon_bin)) =
        (fs::canonicalize(&resolved_link), fs::canonicalize(binary))
    {
        return canon_link == canon_bin;
    }
    false
}

#[cfg(unix)]
fn atomic_replace_symlink(target: &Path, dst: &Path) -> Result<(), String> {
    let parent = dst
        .parent()
        .ok_or_else(|| format!("destination has no parent directory: {}", dst.display()))?;
    let file_name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid destination filename: {}", dst.display()))?;
    let tmp = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    symlink(target, &tmp).map_err(|err| {
        format!(
            "failed to create temp symlink {} -> {}: {err}",
            tmp.display(),
            target.display()
        )
    })?;
    if let Err(err) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "failed to atomically replace {} with symlink: {err}",
            dst.display()
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn atomic_replace_symlink(_target: &Path, _dst: &Path) -> Result<(), String> {
    Err("symlink installer requires a Unix platform".to_owned())
}

#[cfg(unix)]
fn create_new_symlink(target: &Path, dst: &Path) -> Result<(), String> {
    symlink(target, dst).map_err(|err| {
        format!(
            "failed to create symlink {} -> {}: {err}",
            dst.display(),
            target.display()
        )
    })
}

#[cfg(not(unix))]
fn create_new_symlink(_target: &Path, _dst: &Path) -> Result<(), String> {
    Err("symlink installer requires a Unix platform".to_owned())
}

pub fn apply_install(cfg: &InstallConfig) -> Result<Vec<LinkReport>, String> {
    if !cfg.uninstall && !cfg.dry_run {
        fs::create_dir_all(&cfg.bin_dir)
            .map_err(|err| format!("failed to create {}: {err}", cfg.bin_dir.display()))?;
    }

    let expected_target = preferred_link_target(&cfg.bin_dir, &cfg.binary);
    let mut reports = Vec::with_capacity(cfg.applets.len());

    for applet in &cfg.applets {
        validate_applet_name(applet)?;
        let dst = cfg.bin_dir.join(applet);
        let meta = match fs::symlink_metadata(&dst) {
            Ok(m) => Some(m),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(format!("failed to inspect {}: {err}", dst.display()));
            }
        };

        let outcome = if cfg.uninstall {
            match meta {
                None => LinkOutcome::Absent,
                Some(m) if m.file_type().is_symlink() => {
                    if symlink_points_to_binary(&dst, &cfg.bin_dir, &expected_target, &cfg.binary) {
                        if !cfg.dry_run {
                            fs::remove_file(&dst).map_err(|err| {
                                format!("failed to remove symlink {}: {err}", dst.display())
                            })?;
                        }
                        LinkOutcome::Removed
                    } else {
                        let target_desc = fs::read_link(&dst).map_or_else(
                            |_| "unknown target".to_owned(),
                            |p| p.display().to_string(),
                        );
                        LinkOutcome::SkippedProtected(format!(
                            "foreign symlink -> {target_desc} (preserved)"
                        ))
                    }
                }
                Some(m) if m.is_dir() => {
                    LinkOutcome::SkippedProtected("existing directory (preserved)".to_owned())
                }
                Some(_) => {
                    LinkOutcome::SkippedProtected("existing file/wrapper (preserved)".to_owned())
                }
            }
        } else {
            match meta {
                None => {
                    if !cfg.dry_run {
                        create_new_symlink(&expected_target, &dst)?;
                    }
                    LinkOutcome::Created
                }
                Some(m) if m.file_type().is_symlink() => {
                    if symlink_points_to_binary(&dst, &cfg.bin_dir, &expected_target, &cfg.binary) {
                        LinkOutcome::Unchanged
                    } else if cfg.force_applets.contains(applet) {
                        if !cfg.dry_run {
                            atomic_replace_symlink(&expected_target, &dst)?;
                        }
                        LinkOutcome::ReplacedForced
                    } else {
                        let target_desc = fs::read_link(&dst).map_or_else(
                            |_| "unknown target".to_owned(),
                            |p| p.display().to_string(),
                        );
                        LinkOutcome::SkippedProtected(format!(
                            "foreign symlink -> {target_desc} (preserved; pass --force-applet {applet} to replace)"
                        ))
                    }
                }
                Some(m) if m.is_dir() => LinkOutcome::SkippedProtected(
                    "existing directory (never overwritten)".to_owned(),
                ),
                Some(_) => {
                    if cfg.force_applets.contains(applet) {
                        if !cfg.dry_run {
                            atomic_replace_symlink(&expected_target, &dst)?;
                        }
                        LinkOutcome::ReplacedForced
                    } else {
                        LinkOutcome::SkippedProtected(format!(
                            "existing file/wrapper preserved (pass --force-applet {applet} to replace)"
                        ))
                    }
                }
            }
        };

        reports.push(LinkReport {
            applet: applet.clone(),
            path: dst,
            outcome,
        });
    }

    Ok(reports)
}

pub fn run_install(args: &[String]) -> Result<(), String> {
    let cfg = parse_install_args(args)?;
    let reports = apply_install(&cfg)?;
    let prefix = if cfg.dry_run { "[dry-run] " } else { "" };
    let target = preferred_link_target(&cfg.bin_dir, &cfg.binary);

    for r in &reports {
        match &r.outcome {
            LinkOutcome::Created => {
                println!(
                    "{prefix}create    {} -> {}",
                    r.path.display(),
                    target.display()
                );
            }
            LinkOutcome::Unchanged => {
                println!("{prefix}unchanged {}", r.path.display());
            }
            LinkOutcome::ReplacedForced => {
                println!(
                    "{prefix}replace   {} -> {} (--force-applet)",
                    r.path.display(),
                    target.display()
                );
            }
            LinkOutcome::Removed => {
                println!("{prefix}remove    {}", r.path.display());
            }
            LinkOutcome::Absent => {
                println!("{prefix}absent    {}", r.path.display());
            }
            LinkOutcome::SkippedProtected(reason) => {
                println!("{prefix}skip      {}: {reason}", r.path.display());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        InstallConfig, LinkOutcome, apply_install, parse_install_args, validate_applet_name,
    };
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    fn make_temp_dir(label: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "termux-api-rs-install-test-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn validates_applet_names_strictly() {
        assert!(validate_applet_name("termux-clipboard-get").is_ok());
        assert!(validate_applet_name("termux-api-rs").is_err());
        assert!(validate_applet_name("../evil").is_err());
        assert!(validate_applet_name("").is_err());
    }

    #[test]
    fn idempotent_install_preserves_custom_wrappers_and_supports_force_and_uninstall() {
        let dir = make_temp_dir("rust");
        let binary = dir.join("termux-api-rs");
        fs::write(&binary, b"fake-binary").expect("write fake binary");

        // Pre-existing custom user wrapper (e.g. ~/.local/bin/termux-tts-speak)
        let custom_wrapper = dir.join("termux-tts-speak");
        fs::write(&custom_wrapper, b"#!/bin/sh\necho custom-tts\n").expect("write custom wrapper");

        // Pre-existing foreign symlink
        let foreign_target = dir.join("custom-open");
        fs::write(&foreign_target, b"#!/bin/sh\n").expect("write foreign target");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&foreign_target, dir.join("termux-open-url"))
            .expect("create foreign symlink");

        let applets = vec![
            "termux-clipboard-get".to_owned(),
            "termux-tts-speak".to_owned(),
            "termux-open-url".to_owned(),
        ];

        // 1. Dry-run makes zero filesystem mutations
        let dry_cfg = InstallConfig {
            bin_dir: dir.clone(),
            binary: binary.clone(),
            applets: applets.clone(),
            dry_run: true,
            uninstall: false,
            force_applets: BTreeSet::new(),
        };
        let dry_reports = apply_install(&dry_cfg).expect("dry run");
        assert_eq!(dry_reports[0].outcome, LinkOutcome::Created);
        assert!(matches!(
            dry_reports[1].outcome,
            LinkOutcome::SkippedProtected(_)
        ));
        assert!(matches!(
            dry_reports[2].outcome,
            LinkOutcome::SkippedProtected(_)
        ));
        assert!(fs::symlink_metadata(dir.join("termux-clipboard-get")).is_err());

        // 2. First real install creates missing link and protects wrapper + foreign symlink
        let mut cfg = dry_cfg;
        cfg.dry_run = false;
        let first = apply_install(&cfg).expect("first install");
        assert_eq!(first[0].outcome, LinkOutcome::Created);
        assert!(matches!(first[1].outcome, LinkOutcome::SkippedProtected(_)));
        assert!(matches!(first[2].outcome, LinkOutcome::SkippedProtected(_)));
        assert_eq!(
            fs::read(&custom_wrapper).expect("read wrapper"),
            b"#!/bin/sh\necho custom-tts\n"
        );

        // 3. Second install is a clean idempotent no-op
        let second = apply_install(&cfg).expect("second install");
        assert_eq!(second[0].outcome, LinkOutcome::Unchanged);
        assert!(matches!(
            second[1].outcome,
            LinkOutcome::SkippedProtected(_)
        ));
        assert!(matches!(
            second[2].outcome,
            LinkOutcome::SkippedProtected(_)
        ));

        // 4. Uninstall removes ONLY owned symlinks and leaves wrapper + foreign symlink intact
        let mut un_cfg = cfg.clone();
        un_cfg.uninstall = true;
        let un = apply_install(&un_cfg).expect("uninstall");
        assert_eq!(un[0].outcome, LinkOutcome::Removed);
        assert!(matches!(un[1].outcome, LinkOutcome::SkippedProtected(_)));
        assert!(matches!(un[2].outcome, LinkOutcome::SkippedProtected(_)));
        assert!(fs::symlink_metadata(dir.join("termux-clipboard-get")).is_err());
        assert_eq!(
            fs::read(&custom_wrapper).expect("wrapper still intact"),
            b"#!/bin/sh\necho custom-tts\n"
        );

        // 5. Explicit --force-applet replaces ONLY the opted-in applet
        let mut force_cfg = cfg;
        force_cfg
            .force_applets
            .insert("termux-tts-speak".to_owned());
        let forced = apply_install(&force_cfg).expect("forced install");
        assert_eq!(forced[0].outcome, LinkOutcome::Created);
        assert_eq!(forced[1].outcome, LinkOutcome::ReplacedForced);
        assert!(matches!(
            forced[2].outcome,
            LinkOutcome::SkippedProtected(_)
        ));
        assert_eq!(
            fs::read_link(&custom_wrapper).expect("forced link"),
            PathBuf::from("termux-api-rs")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn arg_parser_handles_flags_and_rejects_unknown() {
        let parsed = parse_install_args(&[
            "--bin-dir".to_owned(),
            "/tmp/example-bin".to_owned(),
            "--dry-run".to_owned(),
            "--force-applet".to_owned(),
            "termux-tts-speak".to_owned(),
            "--applets".to_owned(),
            "termux-clipboard-get,termux-tts-speak".to_owned(),
        ])
        .expect("parse args");
        assert!(parsed.dry_run);
        assert!(!parsed.uninstall);
        assert!(parsed.force_applets.contains("termux-tts-speak"));
        assert_eq!(parsed.applets.len(), 2);
        assert!(parse_install_args(&["--bogus".to_owned()]).is_err());
    }

    #[test]
    fn posix_install_script_is_idempotent_and_protects_custom_wrappers() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let script = manifest_dir
            .parent()
            .expect("workspace root")
            .join("scripts/install.sh");
        assert!(script.is_file(), "scripts/install.sh must exist");

        let dir = make_temp_dir("posix");
        let binary = dir.join("termux-api-rs");
        fs::write(
            &binary,
            b"#!/bin/sh\nprintf 'termux-clipboard-get\\ntermux-tts-speak\\n'\n",
        )
        .expect("write mock binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))
                .expect("chmod mock binary");
        }

        let wrapper = dir.join("termux-tts-speak");
        fs::write(&wrapper, b"#!/bin/sh\necho keep-me\n").expect("write custom wrapper");

        // Dry run creates nothing
        let dry = Command::new("sh")
            .arg(&script)
            .args(["--bin-dir"])
            .arg(&dir)
            .arg("--dry-run")
            .output()
            .expect("run install.sh --dry-run");
        assert!(
            dry.status.success(),
            "dry-run stderr: {}",
            String::from_utf8_lossy(&dry.stderr)
        );
        assert!(fs::symlink_metadata(dir.join("termux-clipboard-get")).is_err());

        // Install run #1
        let run1 = Command::new("sh")
            .arg(&script)
            .args(["--bin-dir"])
            .arg(&dir)
            .output()
            .expect("run install.sh #1");
        assert!(
            run1.status.success(),
            "run1 stderr: {}",
            String::from_utf8_lossy(&run1.stderr)
        );
        assert_eq!(
            fs::read_link(dir.join("termux-clipboard-get")).expect("clip link"),
            PathBuf::from("termux-api-rs")
        );
        assert_eq!(
            fs::read(&wrapper).expect("wrapper preserved"),
            b"#!/bin/sh\necho keep-me\n"
        );

        // Install run #2 (idempotent no-op)
        let run2 = Command::new("sh")
            .arg(&script)
            .args(["--bin-dir"])
            .arg(&dir)
            .output()
            .expect("run install.sh #2");
        assert!(run2.status.success());
        let out2 = String::from_utf8_lossy(&run2.stdout);
        assert!(out2.contains("unchanged"), "expected unchanged in: {out2}");
        assert!(out2.contains("skip"), "expected skip in: {out2}");

        // Uninstall preserves wrapper, removes owned symlink
        let un = Command::new("sh")
            .arg(&script)
            .args(["--bin-dir"])
            .arg(&dir)
            .arg("--uninstall")
            .output()
            .expect("run install.sh --uninstall");
        assert!(un.status.success());
        assert!(fs::symlink_metadata(dir.join("termux-clipboard-get")).is_err());
        assert_eq!(
            fs::read(&wrapper).expect("wrapper preserved after uninstall"),
            b"#!/bin/sh\necho keep-me\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
