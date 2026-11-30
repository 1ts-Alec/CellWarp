//! Zero-dependency JSON report serialization, parsing, and baseline regression comparison.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;

use crate::histogram::HistogramSummary;

/// Link shaping verification record measured inside the network namespaces.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShapingVerification {
    pub profile: String,
    pub expected_rtt_ms: f64,
    pub measured_rtt_ms: f64,
    pub expected_loss_pct: f64,
    pub measured_loss_pct: f64,
    pub bandwidth_cap_kbps: u32,
    pub ok: bool,
    pub details: String,
}

/// Complete Phase 6 characterization report emitted by `cwbench analyze`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BenchmarkReport {
    pub timestamp_utc: String,
    pub profile: String,
    pub content: String,
    pub hardware: String,
    pub commit: String,
    pub duration_secs: f64,
    pub host_frames: u64,
    pub client_frames: u64,
    pub joined_frames: u64,
    pub shaping: Option<ShapingVerification>,

    pub compositor_render_us: HistogramSummary,
    pub mailbox_wait_us: HistogramSummary,
    pub encode_us: HistogramSummary,
    pub capture_to_socket_us: HistogramSummary,
    pub host_frame_us: HistogramSummary,
    pub client_decode_us: HistogramSummary,
    pub host_to_present_us: HistogramSummary,
    pub owd_qdelay_us: HistogramSummary,

    pub frame_gaps_over_250ms: u64,
    pub fec_overhead_pct: f64,
    pub reprojection_hz: f64,
    pub qdelay_recovery_ms: Option<f64>,
    pub bitrate_convergence_ms: Option<f64>,
    /// `cellular-rtt-step`: time after the propagation-delay step until the host
    /// is back at full frame rate and ≥ 3 Mbps for a sustained second.
    pub rtt_step_recovery_ms: Option<f64>,
    pub host_trace_drop_pct: f64,
    pub client_trace_drop_pct: f64,
    pub unrecoverable_input_gaps: u64,
    pub audio_underruns: u64,
    pub av_skew_p95_us: u64,
    pub gpu_busy_pct: Option<f64>,
    pub warp_offset_err_p50_pct: Option<f64>,
    pub hud_masked_displacement: Option<f64>,
    pub hud_detect_ms: Option<f64>,
    pub hud_clean_bg_tiles: Option<u32>,
}

impl BenchmarkReport {
    /// Return a deterministic map of stage names to `p95` latency in microseconds.
    pub fn stages_p95_us(&self) -> BTreeMap<String, u64> {
        let mut map = BTreeMap::new();
        map.insert("compositor_render_us".into(), self.compositor_render_us.p95_us);
        map.insert("mailbox_wait_us".into(), self.mailbox_wait_us.p95_us);
        map.insert("encode_us".into(), self.encode_us.p95_us);
        map.insert("capture_to_socket_us".into(), self.capture_to_socket_us.p95_us);
        map.insert("host_frame_us".into(), self.host_frame_us.p95_us);
        map.insert("client_decode_us".into(), self.client_decode_us.p95_us);
        map.insert("host_to_present_us".into(), self.host_to_present_us.p95_us);
        map.insert("owd_qdelay_us".into(), self.owd_qdelay_us.p95_us);
        map
    }

    /// Convert this report into a baseline snapshot.
    pub fn to_baseline(&self) -> Baseline {
        Baseline {
            profile: self.profile.clone(),
            content: self.content.clone(),
            created_utc: self.timestamp_utc.clone(),
            metrics_p95_us: self.stages_p95_us(),
        }
    }

    /// Serialize this report to formatted JSON.
    pub fn to_json_pretty(&self) -> String {
        let mut s = String::with_capacity(4096);
        s.push_str("{\n");
        push_kv_str(&mut s, 1, "timestamp_utc", &self.timestamp_utc, true);
        push_kv_str(&mut s, 1, "profile", &self.profile, true);
        push_kv_str(&mut s, 1, "content", &self.content, true);
        push_kv_str(&mut s, 1, "hardware", &self.hardware, true);
        push_kv_str(&mut s, 1, "commit", &self.commit, true);
        push_kv_f64(&mut s, 1, "duration_secs", self.duration_secs, true);
        push_kv_u64(&mut s, 1, "host_frames", self.host_frames, true);
        push_kv_u64(&mut s, 1, "client_frames", self.client_frames, true);
        push_kv_u64(&mut s, 1, "joined_frames", self.joined_frames, true);
        match &self.shaping {
            Some(sh) => {
                s.push_str("  \"shaping\": ");
                write_shaping_json(&mut s, sh, 1);
                s.push_str(",\n");
            }
            None => {
                s.push_str("  \"shaping\": null,\n");
            }
        }
        write_hist_kv(&mut s, "compositor_render_us", &self.compositor_render_us, true);
        write_hist_kv(&mut s, "mailbox_wait_us", &self.mailbox_wait_us, true);
        write_hist_kv(&mut s, "encode_us", &self.encode_us, true);
        write_hist_kv(&mut s, "capture_to_socket_us", &self.capture_to_socket_us, true);
        write_hist_kv(&mut s, "host_frame_us", &self.host_frame_us, true);
        write_hist_kv(&mut s, "client_decode_us", &self.client_decode_us, true);
        write_hist_kv(&mut s, "host_to_present_us", &self.host_to_present_us, true);
        write_hist_kv(&mut s, "owd_qdelay_us", &self.owd_qdelay_us, true);

        push_kv_u64(&mut s, 1, "frame_gaps_over_250ms", self.frame_gaps_over_250ms, true);
        push_kv_f64(&mut s, 1, "fec_overhead_pct", self.fec_overhead_pct, true);
        push_kv_f64(&mut s, 1, "reprojection_hz", self.reprojection_hz, true);
        push_kv_opt_f64(&mut s, 1, "qdelay_recovery_ms", self.qdelay_recovery_ms, true);
        push_kv_opt_f64(
            &mut s,
            1,
            "bitrate_convergence_ms",
            self.bitrate_convergence_ms,
            true,
        );
        push_kv_opt_f64(&mut s, 1, "rtt_step_recovery_ms", self.rtt_step_recovery_ms, true);
        push_kv_f64(&mut s, 1, "host_trace_drop_pct", self.host_trace_drop_pct, true);
        push_kv_f64(
            &mut s,
            1,
            "client_trace_drop_pct",
            self.client_trace_drop_pct,
            true,
        );
        push_kv_u64(
            &mut s,
            1,
            "unrecoverable_input_gaps",
            self.unrecoverable_input_gaps,
            true,
        );
        push_kv_u64(&mut s, 1, "audio_underruns", self.audio_underruns, true);
        push_kv_u64(&mut s, 1, "av_skew_p95_us", self.av_skew_p95_us, true);
        push_kv_opt_f64(&mut s, 1, "gpu_busy_pct", self.gpu_busy_pct, true);
        push_kv_opt_f64(
            &mut s,
            1,
            "warp_offset_err_p50_pct",
            self.warp_offset_err_p50_pct,
            true,
        );
        push_kv_opt_f64(
            &mut s,
            1,
            "hud_masked_displacement",
            self.hud_masked_displacement,
            true,
        );
        push_kv_opt_f64(&mut s, 1, "hud_detect_ms", self.hud_detect_ms, true);
        push_kv_opt_u32(&mut s, 1, "hud_clean_bg_tiles", self.hud_clean_bg_tiles, false);
        s.push_str("}\n");
        s
    }

    /// Parse a [`BenchmarkReport`] from JSON text.
    pub fn from_json_str(input: &str) -> Result<Self, String> {
        let val = parse_json(input)?;
        let obj = val.as_object()?;
        Ok(Self {
            timestamp_utc: obj_str(obj, "timestamp_utc")?,
            profile: obj_str(obj, "profile")?,
            content: obj_str(obj, "content")?,
            hardware: obj_opt_str(obj, "hardware")?.unwrap_or_default(),
            commit: obj_opt_str(obj, "commit")?.unwrap_or_default(),
            duration_secs: obj_f64(obj, "duration_secs")?,
            host_frames: obj_u64(obj, "host_frames")?,
            client_frames: obj_u64(obj, "client_frames")?,
            joined_frames: obj_u64(obj, "joined_frames")?,
            shaping: match obj.get("shaping") {
                Some(JsonValue::Null) | None => None,
                Some(v) => Some(ShapingVerification::from_json_value(v)?),
            },
            compositor_render_us: hist_from_obj(obj, "compositor_render_us")?,
            mailbox_wait_us: hist_from_obj(obj, "mailbox_wait_us")?,
            encode_us: hist_from_obj(obj, "encode_us")?,
            capture_to_socket_us: hist_from_obj(obj, "capture_to_socket_us")?,
            host_frame_us: hist_from_obj(obj, "host_frame_us")?,
            client_decode_us: hist_from_obj(obj, "client_decode_us")?,
            host_to_present_us: hist_from_obj(obj, "host_to_present_us")?,
            owd_qdelay_us: hist_from_obj(obj, "owd_qdelay_us")?,
            frame_gaps_over_250ms: obj_u64(obj, "frame_gaps_over_250ms")?,
            fec_overhead_pct: obj_f64(obj, "fec_overhead_pct")?,
            reprojection_hz: obj_f64(obj, "reprojection_hz")?,
            qdelay_recovery_ms: obj_opt_f64(obj, "qdelay_recovery_ms")?,
            bitrate_convergence_ms: obj_opt_f64(obj, "bitrate_convergence_ms")?,
            rtt_step_recovery_ms: obj_opt_f64(obj, "rtt_step_recovery_ms")?,
            host_trace_drop_pct: obj_f64(obj, "host_trace_drop_pct")?,
            client_trace_drop_pct: obj_f64(obj, "client_trace_drop_pct")?,
            unrecoverable_input_gaps: obj_u64(obj, "unrecoverable_input_gaps")?,
            audio_underruns: obj_u64(obj, "audio_underruns")?,
            av_skew_p95_us: obj_u64(obj, "av_skew_p95_us")?,
            gpu_busy_pct: obj_opt_f64(obj, "gpu_busy_pct")?,
            warp_offset_err_p50_pct: obj_opt_f64(obj, "warp_offset_err_p50_pct")?,
            hud_masked_displacement: obj_opt_f64(obj, "hud_masked_displacement")?,
            hud_detect_ms: obj_opt_f64(obj, "hud_detect_ms")?,
            hud_clean_bg_tiles: obj_opt_f64(obj, "hud_clean_bg_tiles")?.map(|v| v.round() as u32),
        })
    }

    /// Read a [`BenchmarkReport`] from disk.
    pub fn read_json(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        Self::from_json_str(&text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Write a [`BenchmarkReport`] to disk.
    pub fn write_json(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(path, self.to_json_pretty())
    }
}

impl ShapingVerification {
    /// Parse shaping verification JSON generated by `scripts/cellular-profiles.sh`.
    pub fn from_json_str(input: &str) -> Result<Self, String> {
        let val = parse_json(input)?;
        Self::from_json_value(&val)
    }

    fn from_json_value(val: &JsonValue) -> Result<Self, String> {
        let obj = val.as_object()?;
        Ok(Self {
            profile: obj_str(obj, "profile")?,
            expected_rtt_ms: obj_f64(obj, "expected_rtt_ms")?,
            measured_rtt_ms: obj_f64(obj, "measured_rtt_ms")?,
            expected_loss_pct: obj_f64(obj, "expected_loss_pct")?,
            measured_loss_pct: obj_f64(obj, "measured_loss_pct")?,
            bandwidth_cap_kbps: obj_u64(obj, "bandwidth_cap_kbps")? as u32,
            ok: obj_bool(obj, "ok")?,
            details: obj_opt_str(obj, "details")?.unwrap_or_default(),
        })
    }
}

/// Committed p95 regression baseline for a profile/content pair.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Baseline {
    pub profile: String,
    pub content: String,
    pub created_utc: String,
    pub metrics_p95_us: BTreeMap<String, u64>,
}

impl Baseline {
    pub fn to_json_pretty(&self) -> String {
        let mut s = String::with_capacity(512);
        s.push_str("{\n");
        push_kv_str(&mut s, 1, "profile", &self.profile, true);
        push_kv_str(&mut s, 1, "content", &self.content, true);
        push_kv_str(&mut s, 1, "created_utc", &self.created_utc, true);
        s.push_str("  \"metrics_p95_us\": {\n");
        let len = self.metrics_p95_us.len();
        for (idx, (k, v)) in self.metrics_p95_us.iter().enumerate() {
            push_kv_u64(&mut s, 2, k, *v, idx + 1 < len);
        }
        s.push_str("  }\n}\n");
        s
    }

    pub fn from_json_str(input: &str) -> Result<Self, String> {
        let val = parse_json(input)?;
        let obj = val.as_object()?;
        let metrics_val = obj
            .get("metrics_p95_us")
            .ok_or_else(|| "missing `metrics_p95_us`".to_string())?;
        let metrics_obj = metrics_val.as_object()?;
        let mut metrics_p95_us = BTreeMap::new();
        for (k, v) in metrics_obj {
            metrics_p95_us.insert(k.clone(), v.as_u64()?);
        }
        Ok(Self {
            profile: obj_str(obj, "profile")?,
            content: obj_str(obj, "content")?,
            created_utc: obj_opt_str(obj, "created_utc")?.unwrap_or_default(),
            metrics_p95_us,
        })
    }

    pub fn read_json(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        Self::from_json_str(&text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn write_json(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(path, self.to_json_pretty())
    }
}

/// One metric's comparison between the current report and a baseline.
#[derive(Clone, Debug, PartialEq)]
pub struct ComparisonEntry {
    pub metric: String,
    pub baseline_us: u64,
    pub current_us: u64,
    pub delta_pct: f64,
    pub regressed: bool,
}

/// Aggregate result returned by [`compare`].
#[derive(Clone, Debug, PartialEq)]
pub struct ComparisonResult {
    pub entries: Vec<ComparisonEntry>,
    pub passed: bool,
}

/// Minimum absolute regression (100 us) before flagging relative percentage increases,
/// preventing noise on tiny sub-millisecond stages from tripping the gate.
const MIN_REGRESSION_DELTA_US: u64 = 100;

/// Compare `current` p95 latencies against `baseline` with a maximum allowed regression %.
pub fn compare(
    current: &BenchmarkReport,
    baseline: &Baseline,
    max_p95_regression_pct: f64,
) -> ComparisonResult {
    let cur = current.stages_p95_us();
    let mut entries = Vec::with_capacity(baseline.metrics_p95_us.len());
    let mut passed = true;

    for (metric, &base_us) in &baseline.metrics_p95_us {
        let cur_us = cur.get(metric).copied().unwrap_or(0);
        let delta_pct = if base_us == 0 {
            if cur_us > 0 {
                100.0
            } else {
                0.0
            }
        } else {
            ((cur_us as f64) - (base_us as f64)) * 100.0 / (base_us as f64)
        };
        let abs_inc = cur_us.saturating_sub(base_us);
        let limit = (base_us as f64) * (1.0 + max_p95_regression_pct / 100.0);
        let regressed = (cur_us as f64) > limit && abs_inc > MIN_REGRESSION_DELTA_US;
        if regressed {
            passed = false;
        }
        entries.push(ComparisonEntry {
            metric: metric.clone(),
            baseline_us: base_us,
            current_us: cur_us,
            delta_pct,
            regressed,
        });
    }

    ComparisonResult { entries, passed }
}

// ---------------------------------------------------------------------------
// Zero-dependency JSON writer helpers
// ---------------------------------------------------------------------------

fn indent(out: &mut String, level: usize) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn push_escaped_str(out: &mut String, val: &str) {
    out.push('"');
    for ch in val.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_kv_str(out: &mut String, level: usize, key: &str, val: &str, comma: bool) {
    indent(out, level);
    push_escaped_str(out, key);
    out.push_str(": ");
    push_escaped_str(out, val);
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn push_kv_u64(out: &mut String, level: usize, key: &str, val: u64, comma: bool) {
    indent(out, level);
    push_escaped_str(out, key);
    let _ = write!(out, ": {val}");
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn push_kv_f64(out: &mut String, level: usize, key: &str, val: f64, comma: bool) {
    indent(out, level);
    push_escaped_str(out, key);
    if val.is_finite() {
        let _ = write!(out, ": {val:.3}");
    } else {
        out.push_str(": 0.0");
    }
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn push_kv_bool(out: &mut String, level: usize, key: &str, val: bool, comma: bool) {
    indent(out, level);
    push_escaped_str(out, key);
    let _ = write!(out, ": {val}");
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn push_kv_opt_f64(out: &mut String, level: usize, key: &str, val: Option<f64>, comma: bool) {
    indent(out, level);
    push_escaped_str(out, key);
    match val {
        Some(v) if v.is_finite() => {
            let _ = write!(out, ": {v:.3}");
        }
        _ => out.push_str(": null"),
    }
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn push_kv_opt_u32(out: &mut String, level: usize, key: &str, val: Option<u32>, comma: bool) {
    indent(out, level);
    push_escaped_str(out, key);
    match val {
        Some(v) => {
            let _ = write!(out, ": {v}");
        }
        None => out.push_str(": null"),
    }
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn write_shaping_json(out: &mut String, sh: &ShapingVerification, level: usize) {
    out.push_str("{\n");
    push_kv_str(out, level + 1, "profile", &sh.profile, true);
    push_kv_f64(out, level + 1, "expected_rtt_ms", sh.expected_rtt_ms, true);
    push_kv_f64(out, level + 1, "measured_rtt_ms", sh.measured_rtt_ms, true);
    push_kv_f64(
        out,
        level + 1,
        "expected_loss_pct",
        sh.expected_loss_pct,
        true,
    );
    push_kv_f64(
        out,
        level + 1,
        "measured_loss_pct",
        sh.measured_loss_pct,
        true,
    );
    push_kv_u64(
        out,
        level + 1,
        "bandwidth_cap_kbps",
        u64::from(sh.bandwidth_cap_kbps),
        true,
    );
    push_kv_bool(out, level + 1, "ok", sh.ok, true);
    push_kv_str(out, level + 1, "details", &sh.details, false);
    indent(out, level);
    out.push('}');
}

fn write_hist_kv(out: &mut String, key: &str, h: &HistogramSummary, comma: bool) {
    indent(out, 1);
    push_escaped_str(out, key);
    out.push_str(": {\n");
    push_kv_u64(out, 2, "count", h.count, true);
    push_kv_u64(out, 2, "min_us", h.min_us, true);
    push_kv_f64(out, 2, "mean_us", h.mean_us, true);
    push_kv_u64(out, 2, "p50_us", h.p50_us, true);
    push_kv_u64(out, 2, "p90_us", h.p90_us, true);
    push_kv_u64(out, 2, "p95_us", h.p95_us, true);
    push_kv_u64(out, 2, "p99_us", h.p99_us, true);
    push_kv_u64(out, 2, "p999_us", h.p999_us, true);
    push_kv_u64(out, 2, "max_us", h.max_us, false);
    indent(out, 1);
    out.push('}');
    if comma {
        out.push(',');
    }
    out.push('\n');
}

// ---------------------------------------------------------------------------
// Zero-dependency recursive-descent JSON parser
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn as_object(&self) -> Result<&BTreeMap<String, JsonValue>, String> {
        match self {
            Self::Object(map) => Ok(map),
            _ => Err("expected JSON object".to_string()),
        }
    }

    fn as_str(&self) -> Result<&str, String> {
        match self {
            Self::String(s) => Ok(s),
            _ => Err("expected JSON string".to_string()),
        }
    }

    fn as_bool(&self) -> Result<bool, String> {
        match self {
            Self::Bool(b) => Ok(*b),
            _ => Err("expected JSON boolean".to_string()),
        }
    }

    fn as_f64(&self) -> Result<f64, String> {
        match self {
            Self::Number(n) => Ok(*n),
            _ => Err("expected JSON number".to_string()),
        }
    }

    fn as_u64(&self) -> Result<u64, String> {
        let n = self.as_f64()?;
        if !n.is_finite() || n < 0.0 {
            return Err(format!("expected non-negative integer, got {n}"));
        }
        Ok(n.round() as u64)
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        self.skip_ws();
        match self.bytes.get(self.pos) {
            Some(&b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            other => Err(format!(
                "expected '{}', found {:?} at offset {}",
                expected as char,
                other.map(|b| *b as char),
                self.pos
            )),
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        match self.peek() {
            Some(b'n') => self.parse_lit(b"null", JsonValue::Null),
            Some(b't') => self.parse_lit(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.parse_lit(b"false", JsonValue::Bool(false)),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            other => Err(format!("unexpected byte {:?} at offset {}", other, self.pos)),
        }
    }

    fn parse_lit(&mut self, lit: &[u8], out: JsonValue) -> Result<JsonValue, String> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(out)
        } else {
            Err(format!("invalid literal at offset {}", self.pos))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| "unterminated escape".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = self
                            .bytes
                            .get(self.pos..self.pos + 4)
                            .ok_or_else(|| "short \\u escape".to_string())?;
                        let hex_str = std::str::from_utf8(hex).map_err(|e| e.to_string())?;
                        let code = u32::from_str_radix(hex_str, 16).map_err(|e| e.to_string())?;
                        self.pos += 4;
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                    other => return Err(format!("unknown escape \\{}", other as char)),
                }
            } else {
                // Decode UTF-8 sequence starting at `b`.
                self.pos -= 1;
                let rest = std::str::from_utf8(&self.bytes[self.pos..]).map_err(|e| e.to_string())?;
                let ch = rest.chars().next().ok_or_else(|| "EOF in string".to_string())?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated JSON string".to_string())
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
            )
        {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|e| e.to_string())?;
        let n: f64 = s.parse().map_err(|e| format!("invalid number `{s}`: {e}"))?;
        Ok(JsonValue::Number(n))
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.expect_byte(b'[')?;
        let mut arr = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(arr));
        }
        loop {
            arr.push(self.parse_value()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(arr));
                }
                _ => return Err(format!("expected ',' or ']' at offset {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.expect_byte(b'{')?;
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            let key = self.parse_string()?;
            self.expect_byte(b':')?;
            let val = self.parse_value()?;
            map.insert(key, val);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(format!("expected ',' or '}}' at offset {}", self.pos)),
            }
        }
    }
}

fn parse_json(input: &str) -> Result<JsonValue, String> {
    let mut parser = JsonParser::new(input);
    let val = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing JSON bytes at offset {}", parser.pos));
    }
    Ok(val)
}

fn obj_str(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<String, String> {
    obj.get(key)
        .ok_or_else(|| format!("missing field `{key}`"))?
        .as_str()
        .map(str::to_string)
}

fn obj_opt_str(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => Ok(Some(v.as_str()?.to_string())),
    }
}

fn obj_bool(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<bool, String> {
    obj.get(key)
        .ok_or_else(|| format!("missing field `{key}`"))?
        .as_bool()
}

fn obj_f64(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<f64, String> {
    obj.get(key)
        .ok_or_else(|| format!("missing field `{key}`"))?
        .as_f64()
}

fn obj_opt_f64(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<Option<f64>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => Ok(Some(v.as_f64()?)),
    }
}

fn obj_u64(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<u64, String> {
    obj.get(key)
        .ok_or_else(|| format!("missing field `{key}`"))?
        .as_u64()
}

fn hist_from_obj(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<HistogramSummary, String> {
    let h = obj
        .get(key)
        .ok_or_else(|| format!("missing histogram `{key}`"))?
        .as_object()?;
    Ok(HistogramSummary {
        count: obj_u64(h, "count")?,
        min_us: obj_u64(h, "min_us")?,
        mean_us: obj_f64(h, "mean_us")?,
        p50_us: obj_u64(h, "p50_us")?,
        p90_us: obj_u64(h, "p90_us")?,
        p95_us: obj_u64(h, "p95_us")?,
        p99_us: obj_u64(h, "p99_us")?,
        p999_us: obj_u64(h, "p999_us")?,
        max_us: obj_u64(h, "max_us")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_summary(p95: u64) -> HistogramSummary {
        HistogramSummary {
            count: 1200,
            min_us: 100,
            mean_us: p95 as f64 * 0.7,
            p50_us: p95 / 2,
            p90_us: (p95 * 9) / 10,
            p95_us: p95,
            p99_us: p95 + 500,
            p999_us: p95 + 1200,
            max_us: p95 + 2000,
        }
    }

    #[test]
    fn report_and_baseline_json_roundtrip_and_compare() {
        let report = BenchmarkReport {
            timestamp_utc: "2026-11-29T06:00:00Z".into(),
            profile: "cellular-typical".into(),
            content: "pan-hud".into(),
            hardware: "RX 6750 XT / Ryzen 7 5800X".into(),
            commit: "local".into(),
            duration_secs: 20.0,
            host_frames: 1200,
            client_frames: 1198,
            joined_frames: 1198,
            shaping: Some(ShapingVerification {
                profile: "cellular-typical".into(),
                expected_rtt_ms: 120.0,
                measured_rtt_ms: 120.4,
                expected_loss_pct: 2.0,
                measured_loss_pct: 1.8,
                bandwidth_cap_kbps: 2500,
                ok: true,
                details: "ping ok".into(),
            }),
            compositor_render_us: sample_summary(1100),
            mailbox_wait_us: sample_summary(400),
            encode_us: sample_summary(3200),
            capture_to_socket_us: sample_summary(5200),
            host_frame_us: sample_summary(16_000),
            client_decode_us: sample_summary(4800),
            host_to_present_us: sample_summary(72_000),
            owd_qdelay_us: sample_summary(18_000),
            frame_gaps_over_250ms: 0,
            fec_overhead_pct: 8.5,
            reprojection_hz: 119.8,
            qdelay_recovery_ms: None,
            bitrate_convergence_ms: Some(1450.0),
            rtt_step_recovery_ms: Some(2100.0),
            host_trace_drop_pct: 0.0,
            client_trace_drop_pct: 0.0,
            unrecoverable_input_gaps: 0,
            audio_underruns: 0,
            av_skew_p95_us: 12_000,
            gpu_busy_pct: Some(42.0),
            warp_offset_err_p50_pct: Some(0.8),
            hud_masked_displacement: Some(0.0),
            hud_detect_ms: Some(900.0),
            hud_clean_bg_tiles: Some(0),
        };

        let json = report.to_json_pretty();
        let parsed = BenchmarkReport::from_json_str(&json).unwrap();
        assert_eq!(parsed.profile, report.profile);
        assert_eq!(parsed.host_to_present_us.p95_us, 72_000);
        assert!(parsed.shaping.as_ref().unwrap().ok);
        assert_eq!(parsed.hud_clean_bg_tiles, Some(0));

        let baseline = parsed.to_baseline();
        let base_parsed = Baseline::from_json_str(&baseline.to_json_pretty()).unwrap();
        assert_eq!(base_parsed, baseline);

        // Within 10% tolerance passes.
        let mut within = parsed.clone();
        within.encode_us.p95_us = 3450; // +7.8%
        assert!(compare(&within, &base_parsed, 10.0).passed);

        // >10% regression fails.
        let mut regressed = parsed;
        regressed.encode_us.p95_us = 4100; // +28.1%
        let cmp = compare(&regressed, &base_parsed, 10.0);
        assert!(!cmp.passed);
        assert!(cmp.entries.iter().any(|e| e.metric == "encode_us" && e.regressed));
    }
}
