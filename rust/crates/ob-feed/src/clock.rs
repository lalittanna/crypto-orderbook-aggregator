//! The process-wide monotonic clock that receive times are stamped with.

use std::sync::OnceLock;
use std::time::Instant;

/// Nanoseconds since the first call, on a monotonic clock shared by every thread of the
/// process, so times stamped on different threads can be compared.
pub fn mono_ns() -> u64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    u64::try_from(BASE.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_is_monotonic() {
        let a = mono_ns();
        let b = mono_ns();
        assert!(b >= a);
    }
}
