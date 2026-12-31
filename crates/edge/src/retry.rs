//! Jittered exponential backoff and a small non-cryptographic RNG used for
//! jitter, nonces and search ids.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static RNG_STATE: AtomicU64 = AtomicU64::new(0);

fn next_u64() -> u64 {
    // xorshift64*: plenty for jitter, cnonces and search ids.
    let mut state = RNG_STATE.load(Ordering::Relaxed);
    if state == 0 {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E3779B97F4A7C15)
            ^ ((std::process::id() as u64) << 32)
            ^ 0x2545F4914F6CDD1D;
        state = seed | 1;
    }
    state ^= state >> 12;
    state ^= state << 25;
    state ^= state >> 27;
    RNG_STATE.store(state, Ordering::Relaxed);
    state.wrapping_mul(0x2545F4914F6CDD1D)
}

/// Uniform-ish value in `0..n` (n == 0 returns 0).
pub fn rand_below(n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    next_u64() % n
}

/// `n` random bytes, hex-suitable. Not a CSPRNG — never for secrets.
pub fn rand_bytes(n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| {
            if i % 8 == 0 {
                next_u64();
            }
            (next_u64() >> ((i % 8) * 8)) as u8
        })
        .collect()
}

/// Random lowercase hex string of `len` chars.
pub fn rand_hex(len: usize) -> String {
    rand_bytes(len.div_ceil(2))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        .chars()
        .take(len)
        .collect()
}

/// Exponential backoff with +/-20 % jitter: 1 s, 2 s, 4 s, … capped at `max`.
pub struct Backoff {
    attempt: u32,
    base: Duration,
    max: Duration,
}

impl Backoff {
    pub fn new(base: Duration, max: Duration) -> Self {
        Self { attempt: 0, base, max }
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    pub fn next_delay(&mut self) -> Duration {
        let shift = self.attempt.min(10);
        self.attempt = self.attempt.saturating_add(1);
        let unjittered = self.base.saturating_mul(1u32 << shift).min(self.max);
        let spread = unjittered.as_millis() as u64 / 5;
        let jitter = rand_below(spread.saturating_mul(2).max(1));
        let millis = (unjittered.as_millis() as u64).saturating_sub(spread) + jitter;
        Duration::from_millis(millis.max(50))
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new(Duration::from_secs(1), Duration::from_secs(60))
    }
}
