//! `cwbench` — Phase 6 trace analysis, budget gate, and regression comparison CLI.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use cellwarp_bench::{analyze_traces, evaluate_gate, AnalyzeParams};
use cellwarp_telemetry::{compare, Baseline, BenchmarkReport};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "cwbench",
    about = "CellWarp Phase 6 cellular characterization analyzer and assertion gate"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args)]
struct AnalyzeArgs {
    #[arg(long)]
    host_trace: PathBuf,
    #[arg(long)]
    client_trace: PathBuf,
    #[arg(long)]
    host_meta: Option<PathBuf>,
    #[arg(long)]
    client_meta: Option<PathBuf>,
    #[arg(long)]
    verify_json: Option<PathBuf>,
    #[arg(long)]
    profile: String,
    #[arg(long)]
    content: String,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value = "AMD RX 6750 XT / Ryzen 7 5800X")]
    hardware: String,
    #[arg(long, default_value = "workspace")]
    commit: String,
    #[arg(long)]
    timestamp_utc: Option<String>,
    #[arg(long)]
    gpu_busy_pct: Option<f64>,
    #[arg(long, default_value_t = 0)]
    input_gaps: u64,
    #[arg(long, default_value_t = 0)]
    audio_underruns: u64,
    #[arg(long, default_value_t = 0)]
    av_skew_p95_us: u64,
    #[arg(long)]
    warp_offset_err_p50_pct: Option<f64>,
    #[arg(long)]
    hud_masked_displacement: Option<f64>,
    #[arg(long)]
    hud_detect_ms: Option<f64>,
    #[arg(long)]
    hud_clean_bg_tiles: Option<u32>,
}

#[derive(Subcommand)]
enum Command {
    /// Join host + client CSV traces and emit a JSON BenchmarkReport.
    Analyze(Box<AnalyzeArgs>),
    /// Assert Phase 6 latency/reliability budgets on a JSON BenchmarkReport.
    Gate {
        #[arg(long)]
        report: PathBuf,
    },
    /// Compare a BenchmarkReport against a committed p95 baseline JSON.
    Compare {
        #[arg(long)]
        current: PathBuf,
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long, default_value_t = 10.0)]
        max_regression_pct: f64,
    },
    /// Export a BenchmarkReport into a p95 baseline JSON file.
    Baseline {
        #[arg(long)]
        report: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

fn utc_timestamp_fallback() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("epoch-{secs}")
}

fn print_summary(report: &BenchmarkReport) {
    println!(
        "=== CellWarp Benchmark Summary: {} / {} ({:.1}s) ===",
        report.profile, report.content, report.duration_secs
    );
    println!(
        "frames: host={} client={} joined={} gaps>250ms={} fec_overhead={:.2}% reproj={:.1}Hz trace_drop=(host {:.3}%, client {:.3}%)",
        report.host_frames,
        report.client_frames,
        report.joined_frames,
        report.frame_gaps_over_250ms,
        report.fec_overhead_pct,
        report.reprojection_hz,
        report.host_trace_drop_pct,
        report.client_trace_drop_pct
    );
    for (name, h) in [
        ("compositor_render", &report.compositor_render_us),
        ("mailbox_wait", &report.mailbox_wait_us),
        ("encode", &report.encode_us),
        ("capture_to_socket", &report.capture_to_socket_us),
        ("host_frame", &report.host_frame_us),
        ("client_decode", &report.client_decode_us),
        ("host_to_present", &report.host_to_present_us),
        ("owd_qdelay", &report.owd_qdelay_us),
    ] {
        println!(
            "  {:<18} n={:<5} p50={:6.2}ms  p95={:6.2}ms  p99={:6.2}ms  max={:6.2}ms",
            name,
            h.count,
            h.p50_us as f64 / 1000.0,
            h.p95_us as f64 / 1000.0,
            h.p99_us as f64 / 1000.0,
            h.max_us as f64 / 1000.0,
        );
    }
}

fn run(cli: Cli) -> Result<bool> {
    match cli.command {
        Command::Analyze(args) => {
            let params = AnalyzeParams {
                host_trace: args.host_trace,
                client_trace: args.client_trace,
                host_meta: args.host_meta,
                client_meta: args.client_meta,
                verify_json: args.verify_json,
                profile: args.profile,
                content: args.content,
                hardware: args.hardware,
                commit: args.commit,
                timestamp_utc: args.timestamp_utc.unwrap_or_else(utc_timestamp_fallback),
                gpu_busy_pct: args.gpu_busy_pct,
                input_gaps: args.input_gaps,
                audio_underruns: args.audio_underruns,
                av_skew_p95_us: args.av_skew_p95_us,
                warp_offset_err_p50_pct: args.warp_offset_err_p50_pct,
                hud_masked_displacement: args.hud_masked_displacement,
                hud_detect_ms: args.hud_detect_ms,
                hud_clean_bg_tiles: args.hud_clean_bg_tiles,
            };
            let report = analyze_traces(&params)?;
            report.write_json(&args.out)?;
            print_summary(&report);
            println!("wrote report: {}", args.out.display());
            Ok(true)
        }
        Command::Gate { report } => {
            let parsed = BenchmarkReport::read_json(&report)?;
            let verdict = evaluate_gate(&parsed);
            println!(
                "=== Gate: {} / {} ({}) ===",
                parsed.profile,
                parsed.content,
                if verdict.passed { "PASS" } else { "FAIL" }
            );
            for check in &verdict.checks {
                println!(
                    "  [{}] {:<26} observed={:<28} budget={}",
                    if check.passed { "PASS" } else { "FAIL" },
                    check.name,
                    check.observed,
                    check.budget
                );
            }
            Ok(verdict.passed)
        }
        Command::Compare {
            current,
            baseline,
            max_regression_pct,
        } => {
            let cur = BenchmarkReport::read_json(&current)?;
            let base = Baseline::read_json(&baseline)?;
            let cmp = compare(&cur, &base, max_regression_pct);
            println!(
                "=== Compare vs baseline `{}` ({}, max +{:.1}% p95) ===",
                base.profile,
                if cmp.passed { "PASS" } else { "FAIL" },
                max_regression_pct
            );
            for entry in &cmp.entries {
                println!(
                    "  [{}] {:<22} base={:6.2}ms  cur={:6.2}ms  delta={:+.1}%",
                    if entry.regressed { "FAIL" } else { "OK" },
                    entry.metric,
                    entry.baseline_us as f64 / 1000.0,
                    entry.current_us as f64 / 1000.0,
                    entry.delta_pct
                );
            }
            Ok(cmp.passed)
        }
        Command::Baseline { report, out } => {
            let parsed = BenchmarkReport::read_json(&report)?;
            let base = parsed.to_baseline();
            base.write_json(&out)?;
            println!("wrote baseline: {}", out.display());
            Ok(true)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(err) => {
            eprintln!("cwbench error: {err:#}");
            ExitCode::from(2)
        }
    }
}
