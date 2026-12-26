use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

const DEFAULT_RUNS: usize = 25;
const DEFAULT_WARMUP: usize = 3;
const TERMUX_USR_BIN: &str = "/data/data/com.termux/files/usr/bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchMode {
    Cli,
    Builtin,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchOutput {
    Table,
    Markdown,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchConfig {
    pub mode: BenchMode,
    pub output: BenchOutput,
    pub runs: usize,
    pub warmup: usize,
    pub binary: Option<PathBuf>,
    pub builtin_so: Option<PathBuf>,
    pub compare_stock: bool,
    pub allow_mutate: bool,
    pub custom_cmds: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencyStats {
    pub samples: usize,
    pub min_us: u64,
    pub median_us: u64,
    pub p95_us: u64,
    pub max_us: u64,
    pub mean_us: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchRow {
    pub label: String,
    pub kind: &'static str,
    pub stats: LatencyStats,
    pub stock_median_us: Option<u64>,
}

/// Computes exact `min`, `median`, `p95`, `max`, and integer `mean` (in microseconds).
///
/// # Errors
/// Returns an error if `raw_samples` is empty.
pub fn compute_stats(raw_samples: &[u64]) -> Result<LatencyStats, String> {
    if raw_samples.is_empty() {
        return Err("cannot compute latency stats for 0 samples".to_owned());
    }
    let mut sorted = raw_samples.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let min_us = sorted[0];
    let max_us = sorted[n - 1];
    let median_us = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        u64::midpoint(sorted[n / 2 - 1], sorted[n / 2])
    };
    let p95_idx = (n.saturating_mul(95)).div_ceil(100).saturating_sub(1);
    let p95_us = sorted[p95_idx.min(n - 1)];
    let sum: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
    let mean_us = u64::try_from(sum / u128::try_from(n).unwrap_or(1)).unwrap_or(u64::MAX);

    Ok(LatencyStats {
        samples: n,
        min_us,
        median_us,
        p95_us,
        max_us,
        mean_us,
    })
}

#[must_use]
pub fn format_us(us: u64) -> String {
    if us < 1000 {
        format!("{us} us")
    } else {
        let ms_whole = us / 1000;
        let ms_frac = (us % 1000) / 10;
        format!("{ms_whole}.{ms_frac:02} ms")
    }
}

pub fn parse_bench_args(args: &[String]) -> Result<BenchConfig, String> {
    let mut mode = BenchMode::Cli;
    let mut output = BenchOutput::Table;
    let mut runs = DEFAULT_RUNS;
    let mut warmup = DEFAULT_WARMUP;
    let mut binary = None;
    let mut builtin_so = None;
    let mut compare_stock = false;
    let mut allow_mutate = false;
    let mut custom_cmds = Vec::new();

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--mode" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--mode requires cli, builtin, or all".to_owned())?;
                mode = match raw.as_str() {
                    "cli" => BenchMode::Cli,
                    "builtin" => BenchMode::Builtin,
                    "all" => BenchMode::All,
                    _ => {
                        return Err(format!(
                            "invalid --mode {raw:?} (expected cli, builtin, or all)"
                        ));
                    }
                };
            }
            "--runs" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--runs requires a positive integer".to_owned())?;
                runs = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --runs value: {raw:?}"))?;
                if runs == 0 {
                    return Err("--runs must be >= 1".to_owned());
                }
            }
            "--warmup" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--warmup requires an integer".to_owned())?;
                warmup = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --warmup value: {raw:?}"))?;
            }
            "--binary" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--binary requires a path".to_owned())?;
                binary = Some(PathBuf::from(raw));
            }
            "--builtin" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--builtin requires a .so path".to_owned())?;
                builtin_so = Some(PathBuf::from(raw));
            }
            "--compare-stock" => compare_stock = true,
            "--allow-mutate" => allow_mutate = true,
            "--markdown" => output = BenchOutput::Markdown,
            "--json" => output = BenchOutput::Json,
            "--cmd" => {
                let spec = iter
                    .next()
                    .ok_or_else(|| "--cmd requires label=program [args...]".to_owned())?;
                let Some((label, rest)) = spec.split_once('=') else {
                    return Err(format!("invalid --cmd {spec:?} (expected label=cmd ...)"));
                };
                let cmd_parts: Vec<String> = rest.split_whitespace().map(str::to_owned).collect();
                if label.is_empty() || cmd_parts.is_empty() {
                    return Err(format!("invalid --cmd {spec:?} (empty label or command)"));
                }
                custom_cmds.push((label.to_owned(), cmd_parts));
            }
            other => return Err(format!("unknown bench option: {other}")),
        }
    }

    Ok(BenchConfig {
        mode,
        output,
        runs,
        warmup,
        binary,
        builtin_so,
        compare_stock,
        allow_mutate,
        custom_cmds,
    })
}

fn bench_subprocess(
    program: &Path,
    args: &[&str],
    runs: usize,
    warmup: usize,
) -> Result<LatencyStats, String> {
    for _ in 0..warmup {
        let status = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|err| format!("failed to run {}: {err}", program.display()))?;
        if !status.success() {
            return Err(format!(
                "warmup command failed ({status}): {} {:?}",
                program.display(),
                args
            ));
        }
    }

    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        let status = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|err| format!("failed to run {}: {err}", program.display()))?;
        let elapsed = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
        if !status.success() {
            return Err(format!(
                "benchmark command failed ({status}): {} {:?}",
                program.display(),
                args
            ));
        }
        samples.push(elapsed);
    }
    compute_stats(&samples)
}

fn bench_bash_builtin(
    so_path: &Path,
    command_snippet: &str,
    runs: usize,
    warmup: usize,
) -> Result<LatencyStats, String> {
    if !so_path.is_file() {
        return Err(format!(
            "bash builtin .so not found at {}",
            so_path.display()
        ));
    }
    let script = format!(
        "set -eu; enable -f \"$1\" termux-clipboard-get termux-clipboard-set termux-wake-lock termux-wake-unlock; \
         for _i in $(seq 1 {warmup}); do {command_snippet} >/dev/null 2>&1; done; \
         for _i in $(seq 1 {runs}); do \
           t0=$EPOCHREALTIME; \
           {command_snippet} >/dev/null 2>&1; \
           t1=$EPOCHREALTIME; \
           printf '%s %s\\n' \"$t0\" \"$t1\"; \
         done"
    );
    let out = Command::new("bash")
        .args(["-c", &script, "termux-bench", &so_path.to_string_lossy()])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("failed to invoke bash for builtin bench: {err}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "bash builtin bench failed ({}): {}",
            out.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut samples = Vec::with_capacity(runs);
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(a), Some(b)) = (parts.next(), parts.next()) else {
            continue;
        };
        if let (Some(t0), Some(t1)) = (parse_epochrealtime_us(a), parse_epochrealtime_us(b)) {
            samples.push(t1.saturating_sub(t0));
        }
    }
    compute_stats(&samples)
}

/// Parses Bash `EPOCHREALTIME` (`"1700000000.123456"` or locale comma) into integer microseconds.
#[must_use]
pub fn parse_epochrealtime_us(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let (sec_str, frac_str) = trimmed
        .split_once('.')
        .or_else(|| trimmed.split_once(','))?;
    let secs = sec_str.parse::<u64>().ok()?;
    let mut frac_buf = [b'0'; 6];
    for (slot, byte) in frac_buf.iter_mut().zip(frac_str.bytes()) {
        if !byte.is_ascii_digit() {
            return None;
        }
        *slot = byte;
    }
    let micros = std::str::from_utf8(&frac_buf).ok()?.parse::<u64>().ok()?;
    secs.checked_mul(1_000_000)?.checked_add(micros)
}

fn resolve_cli_binary(root: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    let target_root = env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| root.join("target"), PathBuf::from);
    let release = target_root.join("release/termux-api-rs");
    if release.is_file() {
        return release;
    }
    let debug = target_root.join("debug/termux-api-rs");
    if debug.is_file() {
        return debug;
    }
    PathBuf::from("termux-api-rs")
}

fn resolve_builtin_so(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".local/lib/libtermux_api_bash.so"))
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
            c => out.push(c),
        }
    }
    out
}

fn render_results(rows: &[BenchRow], output: BenchOutput) {
    match output {
        BenchOutput::Json => {
            let mut items = Vec::with_capacity(rows.len());
            for row in rows {
                let stock_json = row
                    .stock_median_us
                    .map_or_else(|| "null".to_owned(), |v| v.to_string());
                items.push(format!(
                    "{{\"label\":\"{}\",\"kind\":\"{}\",\"samples\":{},\"min_us\":{},\"median_us\":{},\"p95_us\":{},\"max_us\":{},\"mean_us\":{},\"stock_median_us\":{stock_json}}}",
                    json_escape(&row.label),
                    row.kind,
                    row.stats.samples,
                    row.stats.min_us,
                    row.stats.median_us,
                    row.stats.p95_us,
                    row.stats.max_us,
                    row.stats.mean_us,
                ));
            }
            println!("{{\"benchmarks\":[{}]}}", items.join(","));
        }
        BenchOutput::Markdown => {
            println!("| Benchmark | Mode | n | Min | Median | p95 | Max | Speedup |");
            println!("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |");
            for row in rows {
                let speedup = match row.stock_median_us {
                    Some(stock) if row.stats.median_us > 0 => {
                        let tenths = (u128::from(stock) * 10) / u128::from(row.stats.median_us);
                        format!("{}.{}x", tenths / 10, tenths % 10)
                    }
                    _ => "—".to_owned(),
                };
                println!(
                    "| `{}` | {} | {} | {} | **{}** | {} | {} | {} |",
                    row.label,
                    row.kind,
                    row.stats.samples,
                    format_us(row.stats.min_us),
                    format_us(row.stats.median_us),
                    format_us(row.stats.p95_us),
                    format_us(row.stats.max_us),
                    speedup
                );
            }
        }
        BenchOutput::Table => {
            println!(
                "{:<28} {:<7} {:>4} {:>10} {:>10} {:>10} {:>10}",
                "benchmark", "mode", "n", "min", "median", "p95", "max"
            );
            for row in rows {
                println!(
                    "{:<28} {:<7} {:>4} {:>10} {:>10} {:>10} {:>10}",
                    row.label,
                    row.kind,
                    row.stats.samples,
                    format_us(row.stats.min_us),
                    format_us(row.stats.median_us),
                    format_us(row.stats.p95_us),
                    format_us(row.stats.max_us),
                );
            }
        }
    }
}

fn run_cli_suite(root: &Path, cfg: &BenchConfig, rows: &mut Vec<BenchRow>) -> Result<(), String> {
    let bin = resolve_cli_binary(root, cfg.binary.as_deref());
    let mut cli_cases: Vec<(&str, Vec<&str>, Option<&str>)> = vec![
        ("termux-api-rs --version", vec!["--version"], None),
        ("termux-api-rs --list", vec!["--list"], None),
    ];
    if Path::new("/dev/binder").exists() {
        cli_cases.push((
            "doctor --status",
            vec!["doctor", "--status", "--no-color"],
            None,
        ));
        cli_cases.push((
            "termux-clipboard-get",
            vec!["termux-clipboard-get"],
            Some("termux-clipboard-get"),
        ));
        if cfg.allow_mutate {
            cli_cases.push((
                "termux-clipboard-set",
                vec!["termux-clipboard-set", "bench-sample"],
                Some("termux-clipboard-set"),
            ));
            cli_cases.push((
                "termux-wake-lock",
                vec!["termux-wake-lock"],
                Some("termux-wake-lock"),
            ));
            cli_cases.push((
                "termux-wake-unlock",
                vec!["termux-wake-unlock"],
                Some("termux-wake-unlock"),
            ));
        }
    }

    for (label, cmd_args, stock_applet) in cli_cases {
        let stats = bench_subprocess(&bin, &cmd_args, cfg.runs, cfg.warmup)?;
        let stock_median_us = if cfg.compare_stock
            && let Some(applet) = stock_applet
        {
            let stock_bin = PathBuf::from(TERMUX_USR_BIN).join(applet);
            if stock_bin.is_file() {
                let stock_args: Vec<&str> = cmd_args.iter().skip(1).copied().collect();
                bench_subprocess(&stock_bin, &stock_args, cfg.runs.min(10), 1)
                    .ok()
                    .map(|s| s.median_us)
            } else {
                None
            }
        } else {
            None
        };
        rows.push(BenchRow {
            label: label.to_owned(),
            kind: "cli",
            stats,
            stock_median_us,
        });
    }
    Ok(())
}

fn run_builtin_suite(cfg: &BenchConfig, rows: &mut Vec<BenchRow>) -> Result<(), String> {
    let so_path = resolve_builtin_so(cfg.builtin_so.as_deref())
        .ok_or_else(|| "cannot determine builtin .so path (pass --builtin <path>)".to_owned())?;
    let mut builtin_cases = vec![("termux-clipboard-get", "termux-clipboard-get")];
    if cfg.allow_mutate {
        builtin_cases.push(("termux-clipboard-set", "termux-clipboard-set bench-sample"));
        builtin_cases.push((
            "wake-lock + wake-unlock",
            "termux-wake-lock && termux-wake-unlock",
        ));
    }
    for (label, snippet) in builtin_cases {
        let stats = bench_bash_builtin(&so_path, snippet, cfg.runs, cfg.warmup)?;
        rows.push(BenchRow {
            label: label.to_owned(),
            kind: "builtin",
            stats,
            stock_median_us: None,
        });
    }
    Ok(())
}

pub fn run_bench(root: &Path, args: &[String]) -> Result<(), String> {
    let cfg = parse_bench_args(args)?;
    let mut rows = Vec::new();

    if !cfg.custom_cmds.is_empty() {
        for (label, cmd_parts) in &cfg.custom_cmds {
            let program = Path::new(&cmd_parts[0]);
            let cmd_args: Vec<&str> = cmd_parts[1..].iter().map(String::as_str).collect();
            let stats = bench_subprocess(program, &cmd_args, cfg.runs, cfg.warmup)?;
            rows.push(BenchRow {
                label: label.clone(),
                kind: "custom",
                stats,
                stock_median_us: None,
            });
        }
        render_results(&rows, cfg.output);
        return Ok(());
    }

    if matches!(cfg.mode, BenchMode::Cli | BenchMode::All) {
        run_cli_suite(root, &cfg, &mut rows)?;
    }
    if matches!(cfg.mode, BenchMode::Builtin | BenchMode::All) {
        run_builtin_suite(&cfg, &mut rows)?;
    }

    render_results(&rows, cfg.output);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        BenchMode, BenchOutput, compute_stats, format_us, parse_bench_args, parse_epochrealtime_us,
    };

    #[test]
    fn stats_engine_computes_exact_min_median_p95_max_and_mean() {
        let odd = compute_stats(&[500, 100, 300, 200, 400]).expect("odd stats");
        assert_eq!(odd.samples, 5);
        assert_eq!(odd.min_us, 100);
        assert_eq!(odd.median_us, 300);
        assert_eq!(odd.p95_us, 500);
        assert_eq!(odd.max_us, 500);
        assert_eq!(odd.mean_us, 300);

        let even = compute_stats(&[10, 20, 30, 40]).expect("even stats");
        assert_eq!(even.median_us, 25);
        assert_eq!(even.p95_us, 40);

        let hundred: Vec<u64> = (1..=100).collect();
        let st = compute_stats(&hundred).expect("100 stats");
        assert_eq!(st.min_us, 1);
        assert_eq!(st.median_us, 50);
        assert_eq!(st.p95_us, 95);
        assert_eq!(st.max_us, 100);

        assert!(compute_stats(&[]).is_err());
    }

    #[test]
    fn formats_microseconds_and_milliseconds_cleanly() {
        assert_eq!(format_us(116), "116 us");
        assert_eq!(format_us(999), "999 us");
        assert_eq!(format_us(1500), "1.50 ms");
        assert_eq!(format_us(7940), "7.94 ms");
    }

    #[test]
    fn epochrealtime_parser_handles_dot_and_comma_separators() {
        assert_eq!(
            parse_epochrealtime_us("1700000000.123456"),
            Some(1_700_000_000_123_456)
        );
        assert_eq!(
            parse_epochrealtime_us("1700000000,000042\n"),
            Some(1_700_000_000_000_042)
        );
        assert_eq!(parse_epochrealtime_us("not-a-timestamp"), None);
    }

    #[test]
    fn bench_arg_parser_validates_modes_counts_and_custom_commands() {
        let cfg = parse_bench_args(&[
            "--mode".to_owned(),
            "all".to_owned(),
            "--runs".to_owned(),
            "15".to_owned(),
            "--warmup".to_owned(),
            "2".to_owned(),
            "--markdown".to_owned(),
            "--compare-stock".to_owned(),
            "--cmd".to_owned(),
            "ver=termux-api-rs --version".to_owned(),
        ])
        .expect("parse bench args");
        assert_eq!(cfg.mode, BenchMode::All);
        assert_eq!(cfg.output, BenchOutput::Markdown);
        assert_eq!(cfg.runs, 15);
        assert_eq!(cfg.warmup, 2);
        assert!(cfg.compare_stock);
        assert_eq!(cfg.custom_cmds.len(), 1);

        assert!(parse_bench_args(&["--runs".to_owned(), "0".to_owned()]).is_err());
        assert!(parse_bench_args(&["--mode".to_owned(), "bogus".to_owned()]).is_err());
        assert!(parse_bench_args(&["--unknown".to_owned()]).is_err());
    }
}
