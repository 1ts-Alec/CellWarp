//! Per-frame host/client trace records and bounded non-blocking CSV drain writer.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

/// Serializable CSV trace record.
pub trait CsvRecord: Send + 'static {
    fn csv_header() -> &'static str;
    fn write_csv_row(&self, out: &mut String);
}

/// Per-frame host attribution emitted by the video encode/pacer pipeline.
#[derive(Clone, Debug, PartialEq)]
pub struct HostFrameTrace {
    pub frame_id: u32,
    pub capture_ts_us: u64,
    pub render_us: u64,
    pub mailbox_wait_us: u64,
    pub encode_us: u64,
    pub slices: u16,
    pub fec_slices: u16,
    pub bytes: u32,
    pub idr: bool,
    pub rir: bool,
    pub pacer_queue_us: u64,
    pub send_span_us: u64,
    pub c2s_us: u64,
    pub target_bitrate_kbps: u32,
    pub target_fps: u16,
    pub qdelay_us: u32,
}

impl HostFrameTrace {
    /// Parse one CSV data row into [`HostFrameTrace`].
    pub fn parse_csv_row(line: &str) -> Result<Self, String> {
        let cols: Vec<&str> = line.trim().split(',').collect();
        if cols.len() != 16 {
            return Err(format!("expected 16 host trace columns, got {}", cols.len()));
        }
        let parse_bool = |s: &str| match s {
            "1" | "true" => Ok(true),
            "0" | "false" => Ok(false),
            _ => Err(format!("invalid bool `{s}`")),
        };
        Ok(Self {
            frame_id: cols[0].parse().map_err(|e| format!("frame_id: {e}"))?,
            capture_ts_us: cols[1].parse().map_err(|e| format!("capture_ts_us: {e}"))?,
            render_us: cols[2].parse().map_err(|e| format!("render_us: {e}"))?,
            mailbox_wait_us: cols[3]
                .parse()
                .map_err(|e| format!("mailbox_wait_us: {e}"))?,
            encode_us: cols[4].parse().map_err(|e| format!("encode_us: {e}"))?,
            slices: cols[5].parse().map_err(|e| format!("slices: {e}"))?,
            fec_slices: cols[6].parse().map_err(|e| format!("fec_slices: {e}"))?,
            bytes: cols[7].parse().map_err(|e| format!("bytes: {e}"))?,
            idr: parse_bool(cols[8])?,
            rir: parse_bool(cols[9])?,
            pacer_queue_us: cols[10].parse().map_err(|e| format!("pacer_queue_us: {e}"))?,
            send_span_us: cols[11].parse().map_err(|e| format!("send_span_us: {e}"))?,
            c2s_us: cols[12].parse().map_err(|e| format!("c2s_us: {e}"))?,
            target_bitrate_kbps: cols[13]
                .parse()
                .map_err(|e| format!("target_bitrate_kbps: {e}"))?,
            target_fps: cols[14].parse().map_err(|e| format!("target_fps: {e}"))?,
            qdelay_us: cols[15].parse().map_err(|e| format!("qdelay_us: {e}"))?,
        })
    }

    /// Read all host frame trace records from a CSV file.
    pub fn read_csv(path: &Path) -> io::Result<Vec<Self>> {
        read_csv_records(path, Self::parse_csv_row)
    }
}

impl CsvRecord for HostFrameTrace {
    fn csv_header() -> &'static str {
        "frame_id,capture_ts_us,render_us,mailbox_wait_us,encode_us,slices,fec_slices,bytes,idr,rir,pacer_queue_us,send_span_us,c2s_us,target_bitrate_kbps,target_fps,qdelay_us"
    }

    fn write_csv_row(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            self.frame_id,
            self.capture_ts_us,
            self.render_us,
            self.mailbox_wait_us,
            self.encode_us,
            self.slices,
            self.fec_slices,
            self.bytes,
            u8::from(self.idr),
            u8::from(self.rir),
            self.pacer_queue_us,
            self.send_span_us,
            self.c2s_us,
            self.target_bitrate_kbps,
            self.target_fps,
            self.qdelay_us
        );
    }
}

/// Per-frame client attribution emitted on frame decode/presentation.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientFrameTrace {
    pub frame_id: u32,
    pub first_slice_ts_us: u64,
    pub last_slice_ts_us: u64,
    pub completed_ts_us: u64,
    pub decode_us: u64,
    pub decoded_w: u32,
    pub decoded_h: u32,
    pub present_ts_us: u64,
    pub warp_offset_u: f32,
    pub warp_offset_v: f32,
    pub warp_ticks: u32,
    pub fec_recovered: u16,
    pub ack_input_seq: u32,
    pub host_encode_ts_us: u32,
    pub owd_us: u32,
}

impl ClientFrameTrace {
    /// Parse one CSV data row into [`ClientFrameTrace`].
    pub fn parse_csv_row(line: &str) -> Result<Self, String> {
        let cols: Vec<&str> = line.trim().split(',').collect();
        if cols.len() != 15 {
            return Err(format!(
                "expected 15 client trace columns, got {}",
                cols.len()
            ));
        }
        Ok(Self {
            frame_id: cols[0].parse().map_err(|e| format!("frame_id: {e}"))?,
            first_slice_ts_us: cols[1]
                .parse()
                .map_err(|e| format!("first_slice_ts_us: {e}"))?,
            last_slice_ts_us: cols[2]
                .parse()
                .map_err(|e| format!("last_slice_ts_us: {e}"))?,
            completed_ts_us: cols[3]
                .parse()
                .map_err(|e| format!("completed_ts_us: {e}"))?,
            decode_us: cols[4].parse().map_err(|e| format!("decode_us: {e}"))?,
            decoded_w: cols[5].parse().map_err(|e| format!("decoded_w: {e}"))?,
            decoded_h: cols[6].parse().map_err(|e| format!("decoded_h: {e}"))?,
            present_ts_us: cols[7].parse().map_err(|e| format!("present_ts_us: {e}"))?,
            warp_offset_u: cols[8].parse().map_err(|e| format!("warp_offset_u: {e}"))?,
            warp_offset_v: cols[9].parse().map_err(|e| format!("warp_offset_v: {e}"))?,
            warp_ticks: cols[10].parse().map_err(|e| format!("warp_ticks: {e}"))?,
            fec_recovered: cols[11].parse().map_err(|e| format!("fec_recovered: {e}"))?,
            ack_input_seq: cols[12].parse().map_err(|e| format!("ack_input_seq: {e}"))?,
            host_encode_ts_us: cols[13]
                .parse()
                .map_err(|e| format!("host_encode_ts_us: {e}"))?,
            owd_us: cols[14].parse().map_err(|e| format!("owd_us: {e}"))?,
        })
    }

    /// Read all client frame trace records from a CSV file.
    pub fn read_csv(path: &Path) -> io::Result<Vec<Self>> {
        read_csv_records(path, Self::parse_csv_row)
    }
}

impl CsvRecord for ClientFrameTrace {
    fn csv_header() -> &'static str {
        "frame_id,first_slice_ts_us,last_slice_ts_us,completed_ts_us,decode_us,decoded_w,decoded_h,present_ts_us,warp_offset_u,warp_offset_v,warp_ticks,fec_recovered,ack_input_seq,host_encode_ts_us,owd_us"
    }

    fn write_csv_row(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "{},{},{},{},{},{},{},{},{:.6},{:.6},{},{},{},{},{}",
            self.frame_id,
            self.first_slice_ts_us,
            self.last_slice_ts_us,
            self.completed_ts_us,
            self.decode_us,
            self.decoded_w,
            self.decoded_h,
            self.present_ts_us,
            self.warp_offset_u,
            self.warp_offset_v,
            self.warp_ticks,
            self.fec_recovered,
            self.ack_input_seq,
            self.host_encode_ts_us,
            self.owd_us
        );
    }
}

fn read_csv_records<T>(
    path: &Path,
    parse: impl Fn(&str) -> Result<T, String>,
) -> io::Result<Vec<T>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() || (idx == 0 && trimmed.starts_with("frame_id,")) {
            continue;
        }
        let rec = parse(trimmed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("line {}: {e}", idx + 1)))?;
        out.push(rec);
    }
    Ok(out)
}

/// Drop and volume counters for [`TraceWriter`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceWriterStats {
    pub observed: u64,
    pub recorded: u64,
    pub written: u64,
    pub dropped: u64,
}

impl TraceWriterStats {
    /// Percentage of sampled trace records dropped because the ring buffer was full.
    pub fn drop_pct(&self) -> f64 {
        if self.recorded == 0 {
            0.0
        } else {
            (self.dropped as f64) * 100.0 / (self.recorded as f64)
        }
    }
}

/// Companion `.meta` path for a trace CSV.
pub fn meta_path_for(csv_path: &Path) -> PathBuf {
    let mut os = csv_path.as_os_str().to_os_string();
    os.push(".meta");
    PathBuf::from(os)
}

/// Persist [`TraceWriterStats`] next to the CSV so offline analysis reads exact drop counts.
pub fn write_trace_meta(csv_path: &Path, stats: TraceWriterStats) -> io::Result<()> {
    let path = meta_path_for(csv_path);
    let content = format!(
        "observed={}\nrecorded={}\nwritten={}\ndropped={}\n",
        stats.observed, stats.recorded, stats.written, stats.dropped
    );
    fs::write(path, content)
}

/// Read [`TraceWriterStats`] from a companion `.meta` file.
pub fn read_trace_meta(path: &Path) -> io::Result<TraceWriterStats> {
    let text = fs::read_to_string(path)?;
    let mut stats = TraceWriterStats::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let Ok(val) = v.trim().parse::<u64>() else {
            continue;
        };
        match k.trim() {
            "observed" => stats.observed = val,
            "recorded" => stats.recorded = val,
            "written" => stats.written = val,
            "dropped" => stats.dropped = val,
            _ => {}
        }
    }
    Ok(stats)
}

struct RingInner<T> {
    queue: VecDeque<T>,
    closed: bool,
}

/// Non-blocking bounded ring-buffer CSV trace writer backed by a drain thread.
pub struct TraceWriter<T: CsvRecord> {
    path: PathBuf,
    capacity: usize,
    sample_every: u32,
    inner: Arc<(Mutex<RingInner<T>>, Condvar)>,
    observed: AtomicU64,
    recorded: AtomicU64,
    written: Arc<AtomicU64>,
    dropped: AtomicU64,
    finished: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl<T: CsvRecord> TraceWriter<T> {
    /// Open `path` for writing CSV trace records with a ring capacity and sampling stride.
    pub fn open(
        path: impl AsRef<Path>,
        capacity: usize,
        sample_every: u32,
    ) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(&path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        writeln!(writer, "{}", T::csv_header())?;
        writer.flush()?;

        let cap = capacity.max(1);
        let inner = Arc::new((
            Mutex::new(RingInner {
                queue: VecDeque::with_capacity(cap),
                closed: false,
            }),
            Condvar::new(),
        ));
        let written = Arc::new(AtomicU64::new(0));
        let inner_bg = inner.clone();
        let written_bg = written.clone();

        let thread = thread::Builder::new()
            .name("cellwarp-trace-drain".to_string())
            .spawn(move || {
                let mut batch: Vec<T> = Vec::with_capacity(64);
                let mut text = String::with_capacity(8192);
                loop {
                    {
                        let (lock, cv) = &*inner_bg;
                        let mut guard = lock.lock().expect("trace ring mutex");
                        while guard.queue.is_empty() && !guard.closed {
                            guard = cv.wait(guard).expect("trace ring mutex");
                        }
                        if guard.queue.is_empty() && guard.closed {
                            break;
                        }
                        batch.extend(guard.queue.drain(..));
                    }
                    text.clear();
                    for item in batch.drain(..) {
                        item.write_csv_row(&mut text);
                        written_bg.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = writer.write_all(text.as_bytes());
                    let _ = writer.flush();
                }
                let _ = writer.flush();
            })?;

        Ok(Self {
            path,
            capacity: cap,
            sample_every: sample_every.max(1),
            inner,
            observed: AtomicU64::new(0),
            recorded: AtomicU64::new(0),
            written,
            dropped: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Output CSV file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Enqueue `record` without blocking; drops and counts on full ring.
    ///
    /// Returns `true` if queued (or skipped by `sample_every`), `false` if dropped.
    pub fn try_push(&self, record: T) -> bool {
        let obs = self.observed.fetch_add(1, Ordering::Relaxed);
        if !obs.is_multiple_of(u64::from(self.sample_every)) {
            return true;
        }
        self.recorded.fetch_add(1, Ordering::Relaxed);
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().expect("trace ring mutex");
        if guard.closed || guard.queue.len() >= self.capacity {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        guard.queue.push_back(record);
        drop(guard);
        cv.notify_one();
        true
    }

    /// Snapshot current counters.
    pub fn stats(&self) -> TraceWriterStats {
        TraceWriterStats {
            observed: self.observed.load(Ordering::Relaxed),
            recorded: self.recorded.load(Ordering::Relaxed),
            written: self.written.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }

    /// Flush all queued records, stop the drain thread, and write the `.meta` sidecar.
    pub fn finish(&self) -> TraceWriterStats {
        if !self.finished.swap(true, Ordering::AcqRel) {
            {
                let (lock, cv) = &*self.inner;
                lock.lock().expect("trace ring mutex").closed = true;
                cv.notify_all();
            }
            if let Some(handle) = self.thread.lock().expect("trace join mutex").take() {
                let _ = handle.join();
            }
            let stats = self.stats();
            let _ = write_trace_meta(&self.path, stats);
            return stats;
        }
        self.stats()
    }
}

impl<T: CsvRecord> Drop for TraceWriter<T> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_csv(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cellwarp-telemetry-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir.join("trace.csv")
    }

    #[test]
    fn host_and_client_csv_records_roundtrip() {
        let host_path = temp_csv("host-rt");
        let client_path = temp_csv("client-rt");
        let hw = TraceWriter::<HostFrameTrace>::open(&host_path, 32, 1).unwrap();
        let cw = TraceWriter::<ClientFrameTrace>::open(&client_path, 32, 1).unwrap();

        let h = HostFrameTrace {
            frame_id: 42,
            capture_ts_us: 1_000_000,
            render_us: 1200,
            mailbox_wait_us: 300,
            encode_us: 2800,
            slices: 18,
            fec_slices: 3,
            bytes: 19_400,
            idr: true,
            rir: false,
            pacer_queue_us: 150,
            send_span_us: 12_500,
            c2s_us: 4450,
            target_bitrate_kbps: 4000,
            target_fps: 60,
            qdelay_us: 14_200,
        };
        let c = ClientFrameTrace {
            frame_id: 42,
            first_slice_ts_us: 1_020_000,
            last_slice_ts_us: 1_032_500,
            completed_ts_us: 1_032_600,
            decode_us: 3100,
            decoded_w: 1280,
            decoded_h: 720,
            present_ts_us: 1_036_000,
            warp_offset_u: -0.0125,
            warp_offset_v: 0.0045,
            warp_ticks: 2,
            fec_recovered: 1,
            ack_input_seq: 999,
            host_encode_ts_us: 55_000,
            owd_us: 12_345,
        };

        assert!(hw.try_push(h.clone()));
        assert!(cw.try_push(c.clone()));
        let hs = hw.finish();
        let cs = cw.finish();
        assert_eq!(hs.written, 1);
        assert_eq!(hs.dropped, 0);
        assert_eq!(cs.written, 1);

        let hosts = HostFrameTrace::read_csv(&host_path).unwrap();
        let clients = ClientFrameTrace::read_csv(&client_path).unwrap();
        assert_eq!(hosts, vec![h]);
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].frame_id, 42);
        assert!((clients[0].warp_offset_u - (-0.0125)).abs() < 1e-5);

        let _ = fs::remove_dir_all(host_path.parent().unwrap());
        let _ = fs::remove_dir_all(client_path.parent().unwrap());
    }

    #[test]
    fn ring_buffer_accounts_drops_when_full() {
        let path = temp_csv("drop-accounting");
        let writer = TraceWriter::<HostFrameTrace>::open(&path, 2, 1).unwrap();
        let mut pushed_ok = 0u64;
        let mut dropped = 0u64;
        for id in 0..500u32 {
            let ok = writer.try_push(HostFrameTrace {
                frame_id: id,
                capture_ts_us: u64::from(id),
                render_us: 100,
                mailbox_wait_us: 10,
                encode_us: 200,
                slices: 4,
                fec_slices: 0,
                bytes: 4000,
                idr: id == 0,
                rir: true,
                pacer_queue_us: 5,
                send_span_us: 50,
                c2s_us: 315,
                target_bitrate_kbps: 2500,
                target_fps: 60,
                qdelay_us: 0,
            });
            if ok {
                pushed_ok += 1;
            } else {
                dropped += 1;
            }
        }
        let stats = writer.finish();
        assert_eq!(stats.recorded, 500);
        assert_eq!(stats.dropped, dropped);
        assert_eq!(stats.written, pushed_ok);
        assert_eq!(stats.written + stats.dropped, stats.recorded);

        let rows = HostFrameTrace::read_csv(&path).unwrap();
        assert_eq!(rows.len() as u64, stats.written);
        let meta = read_trace_meta(&meta_path_for(&path)).unwrap();
        assert_eq!(meta, stats);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
