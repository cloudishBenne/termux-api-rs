use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

pub const ANDROID_TARGET: &str = "aarch64-unknown-linux-musl";
pub const ANDROID_NDK_TARGET: &str = "aarch64-linux-android";
pub const BASH_BUILTIN_PKG: &str = "termux-bash-builtin";
pub const BASH_BUILTIN_SO: &str = "libtermux_api_bash.so";
const ELF_TYPE_DYN: u16 = 3;
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LSB: u8 = 1;
const ELF_MACHINE_AARCH64: u16 = 183;
const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const ANDROID_PAGE_ALIGN: u64 = 0x4000;

fn cargo_target_dir(root: &Path) -> PathBuf {
    env::var_os("CARGO_TARGET_DIR")
        .filter(|val| !val.is_empty())
        .map_or_else(|| root.join("target"), PathBuf::from)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeployTarget {
    Native,
    X86V2,
    Android,
}

impl DeployTarget {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "native" => Ok(Self::Native),
            "x86-64-v2" => Ok(Self::X86V2),
            "android" => Ok(Self::Android),
            _ => Err(format!(
                "invalid --target {value:?} (expected native, x86-64-v2, or android)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployDest {
    Local,
    Ssh(String),
}

fn run_cmd(mut command: Command) -> Result<(), String> {
    let display = format!("{command:?}");
    let status = command
        .status()
        .map_err(|err| format!("failed to start {display}: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("command failed ({status}): {display}"))
    }
}

fn capture_cmd(mut command: Command) -> Result<String, String> {
    let display = format!("{command:?}");
    let output = command
        .output()
        .map_err(|err| format!("failed to start {display}: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "command failed ({}): {display}\n{}",
            output.status,
            stderr.trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|err| format!("non-UTF-8 output from {display}: {err}"))
}

pub fn find_rust_lld() -> Result<PathBuf, String> {
    let mut cmd = Command::new("rustc");
    cmd.args(["--print", "sysroot"]);
    let sysroot = capture_cmd(cmd)?;
    let lib_root = PathBuf::from(sysroot.trim()).join("lib/rustlib");
    let entries = fs::read_dir(&lib_root).map_err(|err| {
        format!(
            "cannot inspect rustlib directory {}: {err}",
            lib_root.display()
        )
    })?;
    for entry in entries.flatten() {
        let candidate = entry.path().join("bin/rust-lld");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "rust-lld not found under {} (install rustup target {ANDROID_TARGET})",
        lib_root.display()
    ))
}

fn apply_static_android_env(cmd: &mut Command, rust_lld: &Path) {
    let rustflags = [
        "-C",
        "linker-flavor=ld.lld",
        "-C",
        "target-feature=+crt-static",
        "-C",
        "link-self-contained=yes",
        "-C",
        "link-arg=-z",
        "-C",
        "link-arg=max-page-size=16384",
    ]
    .join(" ");
    cmd.env("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER", rust_lld)
        .env(
            "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS",
            rustflags,
        );
}

pub fn verify_elf_aarch64_static_bytes(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 64 {
        return Err(format!(
            "binary too small for ELF64 header ({} bytes)",
            bytes.len()
        ));
    }
    if bytes[0..4] != ELF_MAGIC {
        return Err("file is not an ELF binary".to_owned());
    }
    if bytes[4] != ELF_CLASS_64 {
        return Err(format!("expected ELF64 (class 2), got class {}", bytes[4]));
    }
    if bytes[5] != ELF_DATA_LSB {
        return Err(format!(
            "expected little-endian ELF (data 1), got {}",
            bytes[5]
        ));
    }
    let machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    if machine != ELF_MACHINE_AARCH64 {
        return Err(format!(
            "expected EM_AARCH64 ({ELF_MACHINE_AARCH64}), got e_machine={machine}"
        ));
    }
    let phoff = usize::try_from(u64::from_le_bytes([
        bytes[32], bytes[33], bytes[34], bytes[35], bytes[36], bytes[37], bytes[38], bytes[39],
    ]))
    .map_err(|_| "ELF e_phoff overflow".to_owned())?;
    let phentsize = usize::from(u16::from_le_bytes([bytes[54], bytes[55]]));
    let phnum = usize::from(u16::from_le_bytes([bytes[56], bytes[57]]));
    if phentsize < 56 {
        return Err(format!("invalid ELF64 e_phentsize={phentsize}"));
    }
    let mut load_segments = 0_usize;
    for i in 0..phnum {
        let start = phoff
            .checked_add(i.saturating_mul(phentsize))
            .ok_or_else(|| "ELF program header offset overflow".to_owned())?;
        let Some(phdr) = bytes.get(start..start + 56) else {
            return Err("truncated ELF program header table".to_owned());
        };
        let p_type = u32::from_le_bytes([phdr[0], phdr[1], phdr[2], phdr[3]]);
        if p_type == PT_INTERP {
            return Err(
                "binary contains PT_INTERP (expected static ELF without linker64)".to_owned(),
            );
        }
        if p_type == PT_LOAD {
            load_segments += 1;
            let p_align = u64::from_le_bytes([
                phdr[48], phdr[49], phdr[50], phdr[51], phdr[52], phdr[53], phdr[54], phdr[55],
            ]);
            if p_align < ANDROID_PAGE_ALIGN || !p_align.is_power_of_two() {
                return Err(format!(
                    "PT_LOAD segment {i} has p_align=0x{p_align:x} (expected >= 0x{ANDROID_PAGE_ALIGN:x} for 16 KiB Android pages)"
                ));
            }
        }
    }
    if load_segments == 0 {
        return Err("ELF binary has no PT_LOAD segments".to_owned());
    }
    Ok(())
}

pub fn verify_elf_aarch64_cdylib_bytes(bytes: &[u8]) -> Result<(), String> {
    verify_elf_aarch64_static_bytes(bytes)?;
    let e_type = u16::from_le_bytes([bytes[16], bytes[17]]);
    if e_type != ELF_TYPE_DYN {
        return Err(format!(
            "expected ET_DYN shared object ({ELF_TYPE_DYN}), got e_type={e_type}"
        ));
    }
    Ok(())
}

fn verify_elf_aarch64_cdylib_file(path: &Path) -> Result<(), String> {
    let mut file =
        File::open(path).map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    let mut buf = vec![0_u8; 4096];
    let n = file
        .read(&mut buf)
        .map_err(|err| format!("failed to read ELF headers of {}: {err}", path.display()))?;
    buf.truncate(n);
    verify_elf_aarch64_cdylib_bytes(&buf)
        .map_err(|err| format!("{} failed AArch64 cdylib check: {err}", path.display()))
}

fn find_android_ndk_clang() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    for var in ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT"] {
        if let Ok(path) = env::var(var) {
            candidates.push(PathBuf::from(path));
        }
    }
    if let Ok(home) = env::var("HOME") {
        let ndk_parent = PathBuf::from(home).join("Android/Sdk/ndk");
        if let Ok(entries) = fs::read_dir(&ndk_parent) {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort_by(|a, b| b.cmp(a));
            candidates.extend(dirs);
        }
    }
    for ndk in candidates {
        let clang =
            ndk.join("toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android24-clang");
        if clang.is_file() {
            return Ok(clang);
        }
    }
    Err(
        "Android NDK clang (aarch64-linux-android24-clang) not found under ANDROID_NDK_HOME or ~/Android/Sdk/ndk/"
            .to_owned(),
    )
}

pub fn android_bash_builtin(root: &Path) -> Result<PathBuf, String> {
    let clang = find_android_ndk_clang()?;
    let rustflags = "-C link-arg=-Wl,-z,max-page-size=16384";

    let mut clippy = Command::new("cargo");
    clippy
        .current_dir(root)
        .args([
            "clippy",
            "--target",
            ANDROID_NDK_TARGET,
            "-p",
            BASH_BUILTIN_PKG,
            "--lib",
            "--",
            "-D",
            "warnings",
        ])
        .env("CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER", &clang)
        .env("CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS", rustflags);
    run_cmd(clippy)?;

    let mut build = Command::new("cargo");
    build
        .current_dir(root)
        .args([
            "build",
            "--release",
            "--target",
            ANDROID_NDK_TARGET,
            "-p",
            BASH_BUILTIN_PKG,
        ])
        .env("CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER", &clang)
        .env("CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS", rustflags);
    run_cmd(build)?;

    let so_path = cargo_target_dir(root)
        .join(ANDROID_NDK_TARGET)
        .join("release")
        .join(BASH_BUILTIN_SO);
    verify_elf_aarch64_cdylib_file(&so_path)?;
    println!(
        "verified AArch64 ET_DYN cdylib (16 KiB aligned, 0 PT_INTERP): {}",
        so_path.display()
    );
    Ok(so_path)
}

pub fn deploy_bash_ssh(root: &Path, host: &str) -> Result<(), String> {
    validate_ssh_host(host)?;
    let src = android_bash_builtin(root)?;
    let lsha = sha256_file(&src)?;
    let file =
        File::open(&src).map_err(|err| format!("failed to open {}: {err}", src.display()))?;

    let remote_install = format!(
        "mkdir -p \"$HOME/.local/lib\" && cat > \"$HOME/.local/lib/{BASH_BUILTIN_SO}.new\" && chmod 755 \"$HOME/.local/lib/{BASH_BUILTIN_SO}.new\" && mv -f \"$HOME/.local/lib/{BASH_BUILTIN_SO}.new\" \"$HOME/.local/lib/{BASH_BUILTIN_SO}\""
    );
    let mut push = Command::new("ssh");
    push.args(["-o", "BatchMode=yes", "--", host, &remote_install])
        .stdin(Stdio::from(file));
    run_cmd(push)?;

    let remote_sha_cmd = format!("sha256sum \"$HOME/.local/lib/{BASH_BUILTIN_SO}\"");
    let mut verify = Command::new("ssh");
    verify.args(["-n", "-o", "BatchMode=yes", "--", host, &remote_sha_cmd]);
    let stdout = capture_cmd(verify)?;
    let rsha = stdout.split_whitespace().next().ok_or_else(|| {
        format!("unexpected remote sha256sum output for {BASH_BUILTIN_SO} on {host}")
    })?;
    if lsha != rsha {
        return Err(format!(
            "SHA256 mismatch for {BASH_BUILTIN_SO} on {host}: local={lsha} remote={rsha}"
        ));
    }
    println!("deployed {BASH_BUILTIN_SO} -> {host}:~/.local/lib/{BASH_BUILTIN_SO} (SHA256 {lsha})");
    Ok(())
}

pub fn verify_elf_aarch64_file(path: &Path) -> Result<(), String> {
    let mut file =
        File::open(path).map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    let mut buf = vec![0_u8; 4096];
    let n = file
        .read(&mut buf)
        .map_err(|err| format!("failed to read ELF headers of {}: {err}", path.display()))?;
    buf.truncate(n);
    verify_elf_aarch64_static_bytes(&buf)
        .map_err(|err| format!("{} failed static AArch64 ELF check: {err}", path.display()))
}

pub fn android_clippy(root: &Path, packages: &[&str]) -> Result<(), String> {
    let rust_lld = find_rust_lld()?;
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["clippy", "--target", ANDROID_TARGET]);
    for pkg in packages {
        cmd.args(["-p", pkg]);
    }
    cmd.args(["--all-targets", "--", "-D", "warnings"]);
    apply_static_android_env(&mut cmd, &rust_lld);
    run_cmd(cmd)
}

pub fn android_build(root: &Path, packages: &[&str]) -> Result<PathBuf, String> {
    let rust_lld = find_rust_lld()?;
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["build", "--release", "--target", ANDROID_TARGET]);
    for pkg in packages {
        cmd.args(["-p", pkg]);
    }
    apply_static_android_env(&mut cmd, &rust_lld);
    run_cmd(cmd)?;

    let out_dir = cargo_target_dir(root).join(ANDROID_TARGET).join("release");
    for pkg in packages {
        let bin = out_dir.join(pkg);
        verify_elf_aarch64_file(&bin)?;
        println!(
            "verified static ELF64 AArch64 (0 PT_INTERP): {}",
            bin.display()
        );
    }
    Ok(out_dir)
}

fn build_native(root: &Path, packages: &[&str]) -> Result<PathBuf, String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root).args(["build", "--release"]);
    for pkg in packages {
        cmd.args(["-p", pkg]);
    }
    run_cmd(cmd)?;
    Ok(cargo_target_dir(root).join("release"))
}

fn build_x86_v2(root: &Path, packages: &[&str]) -> Result<PathBuf, String> {
    let target_dir = cargo_target_dir(root).join("x86-64-v2");
    let mut rustflags = String::from("-C target-cpu=x86-64-v2");
    if let Ok(home) = env::var("HOME") {
        let mold_bin = PathBuf::from(home).join(".local/lib/mold/bin");
        if mold_bin.join("ld.mold").is_file() || mold_bin.join("mold").is_file() {
            rustflags.push_str(" -C link-arg=-B");
            rustflags.push_str(&mold_bin.to_string_lossy());
            rustflags.push_str(" -C link-arg=-fuse-ld=mold");
        }
    }

    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .env("RUSTFLAGS", rustflags)
        .args(["build", "--release", "--target-dir"])
        .arg(&target_dir);
    for pkg in packages {
        cmd.args(["-p", pkg]);
    }
    run_cmd(cmd)?;
    Ok(target_dir.join("release"))
}

pub fn validate_ssh_host(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("SSH host must not be empty".to_owned());
    }
    if host.starts_with('-') {
        return Err(format!("SSH host {host:?} must not start with '-'"));
    }
    if host.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(format!(
            "SSH host {host:?} contains invalid whitespace or control chars"
        ));
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut cmd = Command::new("sha256sum");
    cmd.arg(path);
    let stdout = capture_cmd(cmd)?;
    stdout
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| format!("unexpected sha256sum output for {}", path.display()))
}

fn deploy_local(bin_dir: &Path, bins: &[&str]) -> Result<(), String> {
    let home = env::var("HOME").map_err(|_| "HOME environment variable is not set".to_owned())?;
    let dest_dir = PathBuf::from(home).join(".local/bin");
    fs::create_dir_all(&dest_dir)
        .map_err(|err| format!("failed to create {}: {err}", dest_dir.display()))?;

    for bin in bins {
        let src = bin_dir.join(bin);
        let lsha = sha256_file(&src)?;
        let tmp = dest_dir.join(format!("{bin}.new"));
        let dst = dest_dir.join(bin);

        fs::copy(&src, &tmp).map_err(|err| {
            format!(
                "failed to copy {} to {}: {err}",
                src.display(),
                tmp.display()
            )
        })?;
        #[cfg(unix)]
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("failed to chmod {}: {err}", tmp.display()))?;
        fs::rename(&tmp, &dst)
            .map_err(|err| format!("failed to atomically replace {}: {err}", dst.display()))?;

        let dsha = sha256_file(&dst)?;
        if lsha != dsha {
            return Err(format!("SHA256 mismatch for local {bin}: {lsha} != {dsha}"));
        }
        println!("deployed {bin} -> {} (SHA256 {lsha})", dst.display());
    }
    Ok(())
}

fn deploy_ssh(host: &str, bin_dir: &Path, bins: &[&str]) -> Result<(), String> {
    validate_ssh_host(host)?;

    for bin in bins {
        let src = bin_dir.join(bin);
        let lsha = sha256_file(&src)?;
        let file =
            File::open(&src).map_err(|err| format!("failed to open {}: {err}", src.display()))?;

        let remote_install = format!(
            "mkdir -p \"$HOME/.local/bin\" && cat > \"$HOME/.local/bin/{bin}.new\" && chmod 755 \"$HOME/.local/bin/{bin}.new\" && mv -f \"$HOME/.local/bin/{bin}.new\" \"$HOME/.local/bin/{bin}\""
        );
        let mut push = Command::new("ssh");
        push.args(["-o", "BatchMode=yes", "--", host, &remote_install])
            .stdin(Stdio::from(file));
        run_cmd(push)?;

        let remote_sha_cmd = format!("sha256sum \"$HOME/.local/bin/{bin}\"");
        let mut verify = Command::new("ssh");
        verify.args(["-n", "-o", "BatchMode=yes", "--", host, &remote_sha_cmd]);
        let stdout = capture_cmd(verify)?;
        let rsha = stdout
            .split_whitespace()
            .next()
            .ok_or_else(|| format!("unexpected remote sha256sum output for {bin} on {host}"))?;
        if lsha != rsha {
            return Err(format!(
                "SHA256 mismatch for {bin} on {host}: local={lsha} remote={rsha}"
            ));
        }
        println!("deployed {bin} -> {host}:~/.local/bin/{bin} (SHA256 {lsha})");
    }
    Ok(())
}

pub fn deploy(
    root: &Path,
    packages: &[&str],
    dest: &DeployDest,
    target: DeployTarget,
) -> Result<(), String> {
    let bin_dir = match target {
        DeployTarget::Native => build_native(root, packages)?,
        DeployTarget::X86V2 => build_x86_v2(root, packages)?,
        DeployTarget::Android => android_build(root, packages)?,
    };

    match dest {
        DeployDest::Local => {
            if target == DeployTarget::Android {
                return Err(
                    "cannot deploy Android aarch64 binaries with --local on Linux host".to_owned(),
                );
            }
            deploy_local(&bin_dir, packages)
        }
        DeployDest::Ssh(host) => deploy_ssh(host, &bin_dir, packages),
    }
}

pub fn deps_check(root: &Path, strict: bool) -> Result<(), String> {
    let lock_path = root.join("Cargo.lock");
    let lock_content = fs::read_to_string(&lock_path)
        .map_err(|err| format!("failed to read {}: {err}", lock_path.display()))?;
    let external_sources: Vec<&str> = lock_content
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("source = "))
        .collect();
    if !external_sources.is_empty() {
        return Err(format!(
            "Cargo.lock contains {} external crate source(s); expected 0 external crates",
            external_sources.len()
        ));
    }

    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["tree", "--duplicates", "--workspace"]);
    let stdout = capture_cmd(cmd)?;
    if stdout.trim().is_empty() {
        println!(
            "deps-check: 0 external crates in Cargo.lock and 0 duplicate workspace dependencies"
        );
        return Ok(());
    }
    print!("{stdout}");
    if strict {
        return Err("duplicate workspace dependencies found (--strict)".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        DeployTarget, ELF_TYPE_DYN, PT_INTERP, validate_ssh_host, verify_elf_aarch64_cdylib_bytes,
        verify_elf_aarch64_static_bytes,
    };

    #[test]
    fn elf_aarch64_static_header_validation_is_fail_closed() {
        let mut valid = [0_u8; 128];
        valid[0..4].copy_from_slice(b"\x7fELF");
        valid[4] = 2;
        valid[5] = 1;
        valid[18..20].copy_from_slice(&183_u16.to_le_bytes());
        valid[32..40].copy_from_slice(&64_u64.to_le_bytes());
        valid[54..56].copy_from_slice(&56_u16.to_le_bytes());
        valid[56..58].copy_from_slice(&1_u16.to_le_bytes());
        valid[64..68].copy_from_slice(&1_u32.to_le_bytes()); // PT_LOAD
        valid[112..120].copy_from_slice(&0x4000_u64.to_le_bytes()); // p_align = 16 KiB
        assert!(verify_elf_aarch64_static_bytes(&valid).is_ok());
        let mut misaligned = valid;
        misaligned[112..120].copy_from_slice(&0x1000_u64.to_le_bytes()); // 4 KiB -> reject
        assert!(verify_elf_aarch64_static_bytes(&misaligned).is_err());
        let mut cdylib = valid;
        cdylib[16..18].copy_from_slice(&ELF_TYPE_DYN.to_le_bytes());
        assert!(verify_elf_aarch64_cdylib_bytes(&cdylib).is_ok());
        assert!(verify_elf_aarch64_cdylib_bytes(&valid).is_err());

        let mut dynamic = valid;
        dynamic[64..68].copy_from_slice(&PT_INTERP.to_le_bytes());
        assert!(verify_elf_aarch64_static_bytes(&dynamic).is_err());

        let mut x86_64 = valid;
        x86_64[18..20].copy_from_slice(&62_u16.to_le_bytes());
        assert!(verify_elf_aarch64_static_bytes(&x86_64).is_err());

        assert!(verify_elf_aarch64_static_bytes(b"not an elf").is_err());
    }

    #[test]
    fn ssh_host_validation_blocks_option_injection() {
        assert!(validate_ssh_host("workstation").is_ok());
        assert!(validate_ssh_host("user@host.example").is_ok());
        assert!(validate_ssh_host("").is_err());
        assert!(validate_ssh_host("-oProxyCommand=id").is_err());
        assert!(validate_ssh_host("host name").is_err());
    }

    #[test]
    fn deploy_target_parser_accepts_known_targets_only() {
        assert_eq!(
            DeployTarget::parse("native").ok(),
            Some(DeployTarget::Native)
        );
        assert_eq!(
            DeployTarget::parse("x86-64-v2").ok(),
            Some(DeployTarget::X86V2)
        );
        assert_eq!(
            DeployTarget::parse("android").ok(),
            Some(DeployTarget::Android)
        );
        assert!(DeployTarget::parse("mips").is_err());
    }
}
