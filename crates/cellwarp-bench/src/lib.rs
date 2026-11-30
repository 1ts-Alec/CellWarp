//! Phase 6 trace analysis, budget assertion gate, and baseline comparison.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use cellwarp_telemetry::trace::meta_path_for;
use cellwarp_telemetry::{
    compare, read_trace_meta, Baseline, BenchmarkReport, ClientFrameTrace, ComparisonResult,
    HostFrameTrace, LatencyHistogram, ShapingVerification,
};

/// Inputs for [`analyze_traces`].
#[derive(Clone, Debug)]
pub struct AnalyzeParams {
    pub host_trace: PathBuf,
    pub client_trace: PathBuf,
    pub host_meta: Option<PathBuf>,
    pub client_meta: Option<PathBuf>,
    pub verify_json: Option<PathBuf>,
    pub profile: String,
    pub content: String,
    pub hardware: String,
    pub commit: String,
    pub timestamp_utc: String,
    pub gpu_busy_pct: Option<f64>,
    pub input_gaps: u64,
    pub audio_underruns: u64,
    pub av_skew_p95_us: u64,
    pub warp_offset_err_p50_pct: Option<f64>,
    pub hud_masked_displacement: Option<f64>,
    pub hud_detect_ms: Option<f64>,
    pub hud_clean_bg_tiles: Option<u32>,
}

/// Analyze raw host + client CSV traces into a [`BenchmarkReport`].
pub fn analyze_traces(params: &AnalyzeParams) -> Result<BenchmarkReport> {
    let host_rows = HostFrameTrace::read_csv(&params.host_trace)
        .with_context(|| format!("reading host trace {}", params.host_trace.display()))?;
    let client_rows = ClientFrameTrace::read_csv(&params.client_trace)
        .with_context(|| format!("reading client trace {}", params.client_trace.display()))?;

    let shaping = match &params.verify_json {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading shaping verify {}", path.display()))?;
            let ver = ShapingVerification::from_json_str(&text)
                .map_err(|e| anyhow::anyhow!("parsing {}: {e}", path.display()))?;
            if !ver.ok {
                bail!(
                    "shaping verification failed for profile `{}`: {}",
                    ver.profile,
                    ver.details
                );
            }
            Some(ver)
        }
        None => None,
    };

    let host_meta_path = params
        .host_meta
        .clone()
        .unwrap_or_else(|| meta_path_for(&params.host_trace));
    let client_meta_path = params
        .client_meta
        .clone()
        .unwrap_or_else(|| meta_path_for(&params.client_trace));

    let host_drop_pct = if host_meta_path.exists() {
        read_trace_meta(&host_meta_path)?.drop_pct()
    } else {
        0.0
    };
    let client_drop_pct = if client_meta_path.exists() {
        read_trace_meta(&client_meta_path)?.drop_pct()
    } else {
        0.0
    };

    Ok(analyze_records(
        &host_rows,
        &client_rows,
        params,
        shaping,
        host_drop_pct,
        client_drop_pct,
    ))
}

/// Pure in-memory aggregation over parsed host and client trace rows.
pub fn analyze_records(
    host_rows: &[HostFrameTrace],
    client_rows: &[ClientFrameTrace],
    params: &AnalyzeParams,
    shaping: Option<ShapingVerification>,
    host_drop_pct: f64,
    client_drop_pct: f64,
) -> BenchmarkReport {
    let mut render_hist = LatencyHistogram::new();
    let mut mailbox_hist = LatencyHistogram::new();
    let mut encode_hist = LatencyHistogram::new();
    let mut c2s_hist = LatencyHistogram::new();
    let mut host_frame_hist = LatencyHistogram::new();
    let mut decode_hist = LatencyHistogram::new();
    let mut h2p_hist = LatencyHistogram::new();
    let mut qdelay_hist = LatencyHistogram::new();

    let mut host_by_id = HashMap::with_capacity(host_rows.len());
    let mut total_slices = 0u64;
    let mut total_fec_slices = 0u64;
    for h in host_rows {
        render_hist.record(h.render_us);
        mailbox_hist.record(h.mailbox_wait_us);
        encode_hist.record(h.encode_us);
        c2s_hist.record(h.c2s_us);
        host_frame_hist.record(h.c2s_us.saturating_add(h.send_span_us));
        total_slices += u64::from(h.slices);
        total_fec_slices += u64::from(h.fec_slices);
        host_by_id.insert(h.frame_id, h);
    }

    let mut joined_frames = 0u64;
    let mut gaps_over_250ms = 0u64;
    let mut total_warp_ticks = 0u64;
    let mut prev_present: Option<u64> = None;

    for c in client_rows {
        decode_hist.record(c.decode_us);
        qdelay_hist.record(u64::from(c.owd_us));
        total_warp_ticks += u64::from(c.warp_ticks);

        if let Some(prev) = prev_present {
            if c.present_ts_us.saturating_sub(prev) > 250_000 {
                gaps_over_250ms += 1;
            }
        }
        prev_present = Some(c.present_ts_us);

        if let Some(h) = host_by_id.get(&c.frame_id) {
            joined_frames += 1;
            h2p_hist.record(c.present_ts_us.saturating_sub(h.capture_ts_us));
        }
    }

    let duration_secs = if client_rows.len() >= 2 {
        let first = client_rows.first().unwrap().present_ts_us;
        let last = client_rows.last().unwrap().present_ts_us;
        last.saturating_sub(first) as f64 / 1_000_000.0
    } else if host_rows.len() >= 2 {
        let first = host_rows.first().unwrap().capture_ts_us;
        let last = host_rows.last().unwrap().capture_ts_us;
        last.saturating_sub(first) as f64 / 1_000_000.0
    } else {
        0.0
    };

    let data_slices = total_slices.saturating_sub(total_fec_slices).max(1);
    let fec_overhead_pct = if total_slices == 0 {
        0.0
    } else {
        (total_fec_slices as f64) * 100.0 / (data_slices as f64)
    };

    let reprojection_hz = if duration_secs > 0.0 {
        (total_warp_ticks as f64) / duration_secs
    } else {
        0.0
    };

    let qdelay_recovery_ms = if params.profile == "cellular-bufferbloat" {
        Some(max_high_qdelay_span_ms(client_rows, 80_000))
    } else {
        None
    };

    let bitrate_convergence_ms = if params.profile == "cellular-swing" {
        Some(measure_swing_convergence_ms(host_rows, 1_200))
    } else {
        None
    };

    let rtt_step_recovery_ms = if params.profile == "cellular-rtt-step" {
        Some(measure_rtt_step_recovery_ms(host_rows, 3_000))
    } else {
        None
    };

    BenchmarkReport {
        timestamp_utc: params.timestamp_utc.clone(),
        profile: params.profile.clone(),
        content: params.content.clone(),
        hardware: params.hardware.clone(),
        commit: params.commit.clone(),
        duration_secs,
        host_frames: host_rows.len() as u64,
        client_frames: client_rows.len() as u64,
        joined_frames,
        shaping,
        compositor_render_us: render_hist.summary(),
        mailbox_wait_us: mailbox_hist.summary(),
        encode_us: encode_hist.summary(),
        capture_to_socket_us: c2s_hist.summary(),
        host_frame_us: host_frame_hist.summary(),
        client_decode_us: decode_hist.summary(),
        host_to_present_us: h2p_hist.summary(),
        owd_qdelay_us: qdelay_hist.summary(),
        frame_gaps_over_250ms: gaps_over_250ms,
        fec_overhead_pct,
        reprojection_hz,
        qdelay_recovery_ms,
        bitrate_convergence_ms,
        rtt_step_recovery_ms,
        host_trace_drop_pct: host_drop_pct,
        client_trace_drop_pct: client_drop_pct,
        unrecoverable_input_gaps: params.input_gaps,
        audio_underruns: params.audio_underruns,
        av_skew_p95_us: params.av_skew_p95_us,
        gpu_busy_pct: params.gpu_busy_pct,
        warp_offset_err_p50_pct: params.warp_offset_err_p50_pct,
        hud_masked_displacement: params.hud_masked_displacement,
        hud_detect_ms: params.hud_detect_ms,
        hud_clean_bg_tiles: params.hud_clean_bg_tiles,
    }
}

fn max_high_qdelay_span_ms(rows: &[ClientFrameTrace], threshold_us: u32) -> f64 {
    let mut spike_start_us: Option<u64> = None;
    let mut max_span_us = 0u64;
    for r in rows {
        if r.owd_us > threshold_us {
            let start = *spike_start_us.get_or_insert(r.present_ts_us);
            max_span_us = max_span_us.max(r.present_ts_us.saturating_sub(start));
        } else {
            spike_start_us = None;
        }
    }
    max_span_us as f64 / 1000.0
}

fn measure_swing_convergence_ms(host_rows: &[HostFrameTrace], step_kbps: u32) -> f64 {
    let Some(first) = host_rows.first() else {
        return 0.0;
    };
    let Some(last) = host_rows.last() else {
        return 0.0;
    };
    let span_us = last.capture_ts_us.saturating_sub(first.capture_ts_us);
    // `cellular-swing` steps down to `step_kbps` at T/3.
    let drop_start_us = first.capture_ts_us + (span_us / 3);
    let upper_kbps = ((step_kbps as f64) * 1.15).round() as u32;
    let lower_kbps = ((step_kbps as f64) * 0.85).round() as u32;

    let mut trigger_ts: Option<u64> = None;
    for r in host_rows {
        if r.capture_ts_us < drop_start_us {
            continue;
        }
        if trigger_ts.is_none() && (r.qdelay_us > 15_000 || r.target_bitrate_kbps <= upper_kbps) {
            trigger_ts = Some(r.capture_ts_us);
        }
        if let Some(t0) = trigger_ts {
            if (lower_kbps..=upper_kbps).contains(&r.target_bitrate_kbps)
                || r.target_bitrate_kbps <= upper_kbps
            {
                return r.capture_ts_us.saturating_sub(t0) as f64 / 1000.0;
            }
        }
    }
    // Never converged within the swing window.
    (span_us / 3) as f64 / 1000.0
}

/// `cellular-rtt-step` changes propagation delay at T/2. Recovery is the time
/// from the step until the host runs at its initial (full) frame rate with a
/// target ≥ `min_kbps` for one sustained second. Before the OWD path-change
/// rebase this took ~10-15 s because the 10 s baseline window read the new
/// path delay as queueing.
fn measure_rtt_step_recovery_ms(host_rows: &[HostFrameTrace], min_kbps: u32) -> f64 {
    let (Some(first), Some(last)) = (host_rows.first(), host_rows.last()) else {
        return 0.0;
    };
    let full_fps = host_rows.iter().map(|r| r.target_fps).max().unwrap_or(60);
    let span_us = last.capture_ts_us.saturating_sub(first.capture_ts_us);
    let step_us = first.capture_ts_us + span_us / 2;
    let healthy = |r: &HostFrameTrace| r.target_fps >= full_fps && r.target_bitrate_kbps >= min_kbps;
    let after: Vec<&HostFrameTrace> = host_rows.iter().filter(|r| r.capture_ts_us >= step_us).collect();
    // Skip the instant right after the step (before the delay is even observed).
    let mut i = after
        .iter()
        .position(|r| !healthy(r) || r.capture_ts_us >= step_us + 2_000_000)
        .unwrap_or(after.len());
    while i < after.len() {
        if healthy(after[i]) {
            let t0 = after[i].capture_ts_us;
            let sustained = after[i..]
                .iter()
                .take_while(|r| r.capture_ts_us < t0 + 1_000_000)
                .all(|r| healthy(r));
            let covers = after.last().is_some_and(|r| r.capture_ts_us >= t0 + 1_000_000);
            if sustained && covers {
                return t0.saturating_sub(step_us) as f64 / 1000.0;
            }
        }
        i += 1;
    }
    last.capture_ts_us.saturating_sub(step_us) as f64 / 1000.0
}

/// One assertion check evaluated by `cwbench gate`.
#[derive(Clone, Debug, PartialEq)]
pub struct GateCheck {
    pub name: String,
    pub observed: String,
    pub budget: String,
    pub passed: bool,
}

/// Complete assertion gate verdict.
#[derive(Clone, Debug, PartialEq)]
pub struct GateResult {
    pub passed: bool,
    pub checks: Vec<GateCheck>,
}

/// Evaluate all Phase 6 characterization budgets against `report`.
pub fn evaluate_gate(report: &BenchmarkReport) -> GateResult {
    let mut checks = Vec::new();
    let mut push = |name: &str, observed: String, budget: String, passed: bool| {
        checks.push(GateCheck {
            name: name.to_string(),
            observed,
            budget,
            passed,
        });
    };

    if let Some(ref sh) = report.shaping {
        push(
            "shaping_verified",
            format!("ok={} (rtt {:.1} ms, loss {:.1}%)", sh.ok, sh.measured_rtt_ms, sh.measured_loss_pct),
            "ok == true".to_string(),
            sh.ok,
        );
    }

    push(
        "joined_frames",
        format!("{}", report.joined_frames),
        "> 0".to_string(),
        report.joined_frames > 0,
    );

    push(
        "compositor_render_p99",
        format!("{:.2} ms", report.compositor_render_us.p99_us as f64 / 1000.0),
        "<= 3.50 ms".to_string(),
        report.compositor_render_us.p99_us <= 3_500,
    );
    push(
        "capture_to_socket_p99",
        format!("{:.2} ms", report.capture_to_socket_us.p99_us as f64 / 1000.0),
        "<= 12.00 ms".to_string(),
        report.capture_to_socket_us.p99_us <= 12_000,
    );
    push(
        "host_frame_p99",
        format!("{:.2} ms", report.host_frame_us.p99_us as f64 / 1000.0),
        "<= 20.00 ms".to_string(),
        report.host_frame_us.p99_us <= 20_000,
    );
    push(
        "client_decode_p99",
        format!("{:.2} ms", report.client_decode_us.p99_us as f64 / 1000.0),
        "<= 10.00 ms".to_string(),
        report.client_decode_us.p99_us <= 10_000,
    );

    let rtt_us = report
        .shaping
        .as_ref()
        .map(|s| (s.measured_rtt_ms * 1000.0).round() as u64)
        .unwrap_or(0);
    let h2p_budget_us = 20_000 + rtt_us;
    push(
        "host_to_present_p99",
        format!("{:.2} ms", report.host_to_present_us.p99_us as f64 / 1000.0),
        format!("<= {:.2} ms (20ms + RTT)", h2p_budget_us as f64 / 1000.0),
        report.host_to_present_us.p99_us <= h2p_budget_us,
    );

    push(
        "unrecoverable_input_gaps",
        format!("{}", report.unrecoverable_input_gaps),
        "== 0".to_string(),
        report.unrecoverable_input_gaps == 0,
    );
    push(
        "frame_gaps_over_250ms",
        format!("{}", report.frame_gaps_over_250ms),
        "== 0".to_string(),
        report.frame_gaps_over_250ms == 0,
    );

    if report.profile == "cellular-bufferbloat" {
        push(
            "owd_qdelay_p99",
            format!("{:.2} ms", report.owd_qdelay_us.p99_us as f64 / 1000.0),
            "<= 80.00 ms".to_string(),
            report.owd_qdelay_us.p99_us <= 80_000,
        );
        if let Some(rec) = report.qdelay_recovery_ms {
            push(
                "qdelay_recovery",
                format!("{rec:.1} ms"),
                "< 3000.0 ms".to_string(),
                rec < 3000.0,
            );
        }
    }

    if report.profile == "cellular-swing" {
        if let Some(conv) = report.bitrate_convergence_ms {
            push(
                "bitrate_convergence",
                format!("{conv:.1} ms"),
                "< 3000.0 ms".to_string(),
                conv < 3000.0,
            );
        }
    }

    if report.profile == "cellular-rtt-step" {
        if let Some(rec) = report.rtt_step_recovery_ms {
            push(
                "rtt_step_recovery",
                format!("{rec:.1} ms"),
                "< 6000.0 ms".to_string(),
                rec < 6000.0,
            );
        }
    }

    if report.profile == "cellular-edge" {
        push(
            "fec_overhead_pct",
            format!("{:.2}%", report.fec_overhead_pct),
            "<= 25.00%".to_string(),
            report.fec_overhead_pct <= 25.0,
        );
    }

    if report.reprojection_hz > 0.0 {
        push(
            "reprojection_hz",
            format!("{:.2} Hz", report.reprojection_hz),
            ">= 115.00 Hz".to_string(),
            report.reprojection_hz >= 115.0,
        );
    }

    if let Some(err) = report.warp_offset_err_p50_pct {
        push(
            "warp_offset_err_p50_pct",
            format!("{err:.2}%"),
            "<= 1.50%".to_string(),
            err <= 1.5,
        );
    }
    if let Some(disp) = report.hud_masked_displacement {
        push(
            "hud_masked_displacement",
            format!("{disp:.3}"),
            "== 0.000".to_string(),
            disp <= 0.0005,
        );
    }
    if let Some(detect) = report.hud_detect_ms {
        push(
            "hud_detect_ms",
            format!("{detect:.1} ms"),
            "< 2000.0 ms".to_string(),
            detect < 2000.0,
        );
    }
    if let Some(tiles) = report.hud_clean_bg_tiles {
        push(
            "hud_clean_bg_tiles",
            format!("{tiles}"),
            "<= 2".to_string(),
            tiles <= 2,
        );
    }

    push(
        "audio_underruns",
        format!("{}", report.audio_underruns),
        "<= 1".to_string(),
        report.audio_underruns <= 1,
    );
    push(
        "av_skew_p95",
        format!("{:.2} ms", report.av_skew_p95_us as f64 / 1000.0),
        "<= 40.00 ms".to_string(),
        report.av_skew_p95_us <= 40_000,
    );

    let max_drop_pct = report.host_trace_drop_pct.max(report.client_trace_drop_pct);
    push(
        "trace_drop_pct",
        format!("{max_drop_pct:.4}%"),
        "< 0.1000%".to_string(),
        max_drop_pct < 0.1,
    );

    if let Some(gpu) = report.gpu_busy_pct {
        push(
            "gpu_headroom",
            format!("{gpu:.1}%"),
            "< 85.0%".to_string(),
            gpu < 85.0,
        );
    }

    let passed = checks.iter().all(|c| c.passed);
    GateResult { passed, checks }
}

/// Compare `current` against `baseline` using `max_regression_pct`.
pub fn compare_against_baseline(
    current: &BenchmarkReport,
    baseline: &Baseline,
    max_regression_pct: f64,
) -> ComparisonResult {
    compare(current, baseline, max_regression_pct)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_host(id: u32, cap: u64, slices: u16, fec: u16, bitrate: u32, qdelay: u32) -> HostFrameTrace {
        HostFrameTrace {
            frame_id: id,
            capture_ts_us: cap,
            render_us: 1100,
            mailbox_wait_us: 300,
            encode_us: 3200,
            slices,
            fec_slices: fec,
            bytes: 12_000,
            idr: id == 0,
            rir: true,
            pacer_queue_us: 120,
            send_span_us: 11_000,
            c2s_us: 4720,
            target_bitrate_kbps: bitrate,
            target_fps: 60,
            qdelay_us: qdelay,
        }
    }

    fn mk_client(id: u32, present: u64, decode_us: u64, owd_us: u32, warp_ticks: u32) -> ClientFrameTrace {
        ClientFrameTrace {
            frame_id: id,
            first_slice_ts_us: present - 10_000,
            last_slice_ts_us: present - 3_500,
            completed_ts_us: present - 3_400,
            decode_us,
            decoded_w: 1280,
            decoded_h: 720,
            present_ts_us: present,
            warp_offset_u: 0.0,
            warp_offset_v: 0.0,
            warp_ticks,
            fec_recovered: 0,
            ack_input_seq: id + 1,
            host_encode_ts_us: id * 16_667,
            owd_us,
        }
    }

    fn base_params(profile: &str) -> AnalyzeParams {
        AnalyzeParams {
            host_trace: PathBuf::from("host.csv"),
            client_trace: PathBuf::from("client.csv"),
            host_meta: None,
            client_meta: None,
            verify_json: None,
            profile: profile.into(),
            content: "pan-hud".into(),
            hardware: "RX 6750 XT".into(),
            commit: "test".into(),
            timestamp_utc: "2026-11-29T06:00:00Z".into(),
            gpu_busy_pct: Some(45.0),
            input_gaps: 0,
            audio_underruns: 0,
            av_skew_p95_us: 0,
            warp_offset_err_p50_pct: None,
            hud_masked_displacement: None,
            hud_detect_ms: None,
            hud_clean_bg_tiles: None,
        }
    }

    #[test]
    fn joins_traces_computes_metrics_and_passes_gate() {
        let mut hosts = Vec::new();
        let mut clients = Vec::new();
        for i in 0..120u32 {
            let cap = 1_000_000 + u64::from(i) * 16_667;
            hosts.push(mk_host(i, cap, 12, 2, 2500, 8_000));
            clients.push(mk_client(i, cap + 68_000, 4_500, 8_000, 2));
        }
        let shaping = ShapingVerification {
            profile: "cellular-edge".into(),
            expected_rtt_ms: 200.0,
            measured_rtt_ms: 200.0,
            expected_loss_pct: 5.0,
            measured_loss_pct: 4.5,
            bandwidth_cap_kbps: 1200,
            ok: true,
            details: "ok".into(),
        };
        let report = analyze_records(&hosts, &clients, &base_params("cellular-edge"), Some(shaping), 0.0, 0.0);
        assert_eq!(report.joined_frames, 120);
        assert_eq!(report.frame_gaps_over_250ms, 0);
        // 2 FEC slices out of 10 data slices = 20%.
        assert!((report.fec_overhead_pct - 20.0).abs() < 0.01);
        assert!(report.reprojection_hz > 118.0);
        assert_eq!(report.host_to_present_us.p99_us, 68_000);

        let gate = evaluate_gate(&report);
        assert!(gate.passed, "expected gate pass: {:?}", gate.checks);
    }

    #[test]
    fn gate_flags_frame_gap_and_latency_breach() {
        let hosts = vec![
            mk_host(0, 1_000_000, 10, 4, 1200, 100_000),
            mk_host(1, 1_300_000, 10, 4, 1200, 100_000),
        ];
        let clients = vec![
            mk_client(0, 1_050_000, 12_000, 95_000, 1),
            mk_client(1, 1_350_000, 12_000, 95_000, 1), // 300 ms gap
        ];
        let report = analyze_records(&hosts, &clients, &base_params("cellular-bufferbloat"), None, 0.0, 0.2);
        let gate = evaluate_gate(&report);
        assert!(!gate.passed);
        assert!(gate.checks.iter().any(|c| c.name == "frame_gaps_over_250ms" && !c.passed));
        assert!(gate.checks.iter().any(|c| c.name == "client_decode_p99" && !c.passed));
        assert!(gate.checks.iter().any(|c| c.name == "owd_qdelay_p99" && !c.passed));
        assert!(gate.checks.iter().any(|c| c.name == "trace_drop_pct" && !c.passed));
    }

    #[test]
    fn baseline_compare_detects_p95_regression() {
        let mut hosts = Vec::new();
        let mut clients = Vec::new();
        for i in 0..60u32 {
            let cap = 1_000_000 + u64::from(i) * 16_667;
            hosts.push(mk_host(i, cap, 10, 0, 4000, 1_000));
            clients.push(mk_client(i, cap + 15_000, 3_000, 1_000, 2));
        }
        let base_report = analyze_records(&hosts, &clients, &base_params("wifi-baseline"), None, 0.0, 0.0);
        let baseline = base_report.to_baseline();

        let slower_clients: Vec<_> = (0..60u32)
            .map(|i| mk_client(i, 1_000_000 + u64::from(i) * 16_667 + 25_000, 4_500, 1_000, 2))
            .collect();
        let regressed = analyze_records(&hosts, &slower_clients, &base_params("wifi-baseline"), None, 0.0, 0.0);
        let cmp = compare_against_baseline(&regressed, &baseline, 10.0);
        assert!(!cmp.passed);
        assert!(cmp.entries.iter().any(|e| e.metric == "client_decode_us" && e.regressed));
    }
}
