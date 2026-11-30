//! In-memory copy of the most recent log lines, served by the web UI.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

/// Lines kept in memory.
pub const LOG_RING_LINES: usize = 2_000;

/// One captured log line.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LogLine {
    /// `ERROR` / `WARN` / `INFO` / `DEBUG` / `TRACE` (or `""` when unknown).
    pub level: String,
    pub text: String,
}

/// Ring buffer of formatted log lines; plug into `tracing_subscriber::fmt`
/// with `.with_writer(ring.clone())` (ANSI off).
#[derive(Clone, Default)]
pub struct LogRing(Arc<Mutex<VecDeque<LogLine>>>);

impl LogRing {
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&self, text: &str) {
        let text = text.trim_end();
        if text.is_empty() {
            return;
        }
        let level = ["ERROR", "WARN", "INFO", "DEBUG", "TRACE"]
            .iter()
            .find(|l| text.split_whitespace().take(3).any(|w| w == **l))
            .map(|l| l.to_string())
            .unwrap_or_default();
        if let Ok(mut q) = self.0.lock() {
            if q.len() >= LOG_RING_LINES {
                q.pop_front();
            }
            q.push_back(LogLine {
                level,
                text: text.to_string(),
            });
        }
    }

    /// Lines at or above `min_level` (`None` = all), oldest first, at most `limit`.
    pub fn lines(&self, min_level: Option<&str>, limit: usize) -> Vec<LogLine> {
        let rank = |l: &str| match l {
            "ERROR" => 4,
            "WARN" => 3,
            "INFO" => 2,
            "DEBUG" => 1,
            _ => 0,
        };
        let min = min_level.map(rank).unwrap_or(0);
        let q = match self.0.lock() {
            Ok(q) => q,
            Err(_) => return Vec::new(),
        };
        let mut out: Vec<LogLine> = q.iter().filter(|l| rank(&l.level) >= min).cloned().collect();
        if out.len() > limit {
            out.drain(..out.len() - limit);
        }
        out
    }
}

/// Per-event writer: buffers one formatted event, pushes it on drop.
pub struct RingWriter {
    ring: LogRing,
    buf: Vec<u8>,
}

impl Write for RingWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for RingWriter {
    fn drop(&mut self) {
        let text = String::from_utf8_lossy(&self.buf);
        for line in text.lines() {
            self.ring.push(line);
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogRing {
    type Writer = RingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RingWriter {
            ring: self.clone(),
            buf: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_levels_and_filters() {
        let ring = LogRing::new();
        {
            let mut w = tracing_subscriber::fmt::MakeWriter::make_writer(&ring);
            w.write_all(b"2026-11-30T18:00:00Z  INFO cellwarp_host: listening\n").unwrap();
        }
        {
            let mut w = tracing_subscriber::fmt::MakeWriter::make_writer(&ring);
            w.write_all(b"2026-11-30T18:00:01Z  WARN cellwarp_host: slow\n").unwrap();
        }
        assert_eq!(ring.lines(None, 10).len(), 2);
        let warn = ring.lines(Some("WARN"), 10);
        assert_eq!(warn.len(), 1);
        assert_eq!(warn[0].level, "WARN");
        for i in 0..(LOG_RING_LINES + 5) {
            ring.push(&format!("x INFO line {i}"));
        }
        assert_eq!(ring.lines(None, usize::MAX).len(), LOG_RING_LINES);
        assert_eq!(ring.lines(None, 3).len(), 3);
    }
}
