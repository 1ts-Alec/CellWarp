//! Cross-process monotonic microsecond clock backed by `CLOCK_MONOTONIC`.

use std::sync::OnceLock;
use std::time::Instant;

#[cfg(target_os = "linux")]
#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[cfg(target_os = "linux")]
extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
}

/// Read the system-wide monotonic clock in microseconds (`CLOCK_MONOTONIC` on Linux).
///
/// Host and client processes on the same host (including across network namespaces)
/// observe the same `CLOCK_MONOTONIC` epoch, enabling exact cross-process latency joins.
#[inline]
pub fn monotonic_us() -> u64 {
    #[cfg(target_os = "linux")]
    {
        const CLOCK_MONOTONIC: i32 = 1;
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid aligned `timespec` out-pointer for POSIX `clock_gettime`.
        if unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) } == 0
            && ts.tv_sec >= 0
            && ts.tv_nsec >= 0
        {
            return (ts.tv_sec as u64)
                .saturating_mul(1_000_000)
                .saturating_add((ts.tv_nsec as u64) / 1_000);
        }
    }

    static FALLBACK_EPOCH: OnceLock<Instant> = OnceLock::new();
    let origin = FALLBACK_EPOCH.get_or_init(Instant::now);
    origin.elapsed().as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_clock_advances_monotonically() {
        let a = monotonic_us();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = monotonic_us();
        assert!(b >= a + 1_000, "a={a} b={b}");
    }
}
