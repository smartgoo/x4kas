//! The wallets' settings (`~/.x4kas/wallet.toml`): when open wallets lock by themselves.
//! [`AutoLock`] decides when, from the clocks and the user's input; the controller ticks
//! it every second, whether or not the GUI draws (a minimized window draws nothing), and
//! closes the open wallets then (the CLI's commands never stay open).

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// The idle periods Settings offers, in minutes (0: never).
pub const AUTO_LOCK_CHOICES: [u32; 7] = [0, 1, 5, 15, 30, 60, 240];
/// A clock that counts sleep ahead of one that doesn't by this much means the machine
/// slept.
const SLEEP_GAP: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WalletSettings {
    /// Lock (close) every open wallet after this many minutes without input; 0 never.
    pub auto_lock_minutes: u32,
    /// Lock them when the machine wakes from sleep.
    pub lock_on_sleep: bool,
}

impl Default for WalletSettings {
    fn default() -> Self {
        WalletSettings {
            auto_lock_minutes: 15,
            lock_on_sleep: true,
        }
    }
}

impl WalletSettings {
    pub fn path() -> PathBuf {
        crate::config::data_dir().join("wallet.toml")
    }

    /// The settings on disk; defaults with a warning when the file doesn't parse.
    pub fn load() -> (Self, Option<String>) {
        match std::fs::read_to_string(Self::path()) {
            Ok(text) => match toml::from_str(&text) {
                Ok(s) => (s, None),
                Err(e) => (
                    Self::default(),
                    Some(format!(
                        "{}: {e}; using the defaults",
                        Self::path().display()
                    )),
                ),
            },
            Err(_) => (Self::default(), None),
        }
    }

    /// Save, under the file's lock.
    pub fn save(&self) -> Result<()> {
        let settings = *self;
        crate::config::update_toml_file(&Self::path(), |_| {
            Ok(((), toml::to_string_pretty(&settings)?))
        })
    }

    pub fn auto_lock_label(minutes: u32) -> String {
        match minutes {
            0 => "Never".into(),
            m if m % 60 == 0 => format!("After {} h", m / 60),
            m => format!("After {m} min"),
        }
    }
}

/// Why the wallets locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockReason {
    Idle(u32),
    Sleep,
}

impl LockReason {
    pub fn text(self) -> String {
        match self {
            LockReason::Idle(m) => format!("Wallets locked after {m} min without activity"),
            LockReason::Sleep => "Wallets locked: the computer slept".into(),
        }
    }
}

/// The idle and sleep clock behind auto-lock: fed with two monotonic clocks, one that
/// stands still while the machine sleeps and one that doesn't ([`clocks`]), and whether
/// the user did anything since the last tick.
#[derive(Debug, Clone)]
pub struct AutoLock {
    awake: Duration,
    total: Duration,
    idle: Duration,
}

impl AutoLock {
    pub fn new(awake: Duration, total: Duration) -> Self {
        AutoLock {
            awake,
            total,
            idle: Duration::ZERO,
        }
    }

    /// Advance the clocks; `Some` when the open wallets should lock now. The gap between
    /// the clock that counts sleep and the one that doesn't is the sleep, and it counts
    /// as idle time too.
    pub fn tick(
        &mut self,
        awake: Duration,
        total: Duration,
        input: bool,
        settings: &WalletSettings,
    ) -> Option<LockReason> {
        let awake_delta = awake.saturating_sub(self.awake);
        let total_delta = total.saturating_sub(self.total);
        self.awake = awake.max(self.awake);
        self.total = total.max(self.total);
        let slept = total_delta > awake_delta + SLEEP_GAP;
        // The time since the last tick counts before the input that ends it: input
        // after a sleep or a stall was idle all along.
        self.idle = self.idle.saturating_add(awake_delta.max(total_delta));
        if slept && settings.lock_on_sleep {
            self.idle = Duration::ZERO;
            return Some(LockReason::Sleep);
        }
        let limit = settings.auto_lock_minutes;
        if limit > 0 && self.idle >= Duration::from_secs(limit as u64 * 60) {
            self.idle = Duration::ZERO;
            return Some(LockReason::Idle(limit));
        }
        if input {
            self.idle = Duration::ZERO;
        }
        None
    }
}

/// `(awake, total)`: a monotonic clock that stands still while the machine sleeps, and
/// one that doesn't. Neither follows the wall clock, so a clock change (an NTP
/// correction, the user setting the time) is never taken for a sleep. Where the system
/// has no such pair (Windows), the total is the wall clock's progress, never going back.
pub fn clocks() -> (Duration, Duration) {
    #[cfg(target_os = "macos")]
    const CLOCKS: (libc::clockid_t, libc::clockid_t) =
        (libc::CLOCK_UPTIME_RAW, libc::CLOCK_MONOTONIC_RAW);
    #[cfg(all(unix, not(target_os = "macos")))]
    const CLOCKS: (libc::clockid_t, libc::clockid_t) =
        (libc::CLOCK_MONOTONIC, libc::CLOCK_BOOTTIME);
    #[cfg(unix)]
    {
        fn read(id: libc::clockid_t) -> Option<Duration> {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `ts` is a valid, writable timespec.
            let ok = unsafe { libc::clock_gettime(id, &mut ts) } == 0;
            ok.then(|| Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
        }
        if let (Some(awake), Some(total)) = (read(CLOCKS.0), read(CLOCKS.1)) {
            return (awake, total);
        }
    }
    fallback_clocks()
}

/// The process's monotonic clock, and the wall clock's progress since it started.
fn fallback_clocks() -> (Duration, Duration) {
    use std::sync::OnceLock;
    use std::time::{Instant, SystemTime};
    static START: OnceLock<(Instant, SystemTime)> = OnceLock::new();
    let (mono, wall) = START.get_or_init(|| (Instant::now(), SystemTime::now()));
    let awake = mono.elapsed();
    let total = SystemTime::now().duration_since(*wall).unwrap_or_default();
    (awake, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: WalletSettings = WalletSettings {
        auto_lock_minutes: 5,
        lock_on_sleep: true,
    };

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn input_after_a_stall_still_locks() {
        let mut lock = AutoLock::new(Duration::ZERO, Duration::ZERO);
        // No tick for six minutes, then one carrying input.
        assert_eq!(
            lock.tick(secs(360), secs(360), true, &S),
            Some(LockReason::Idle(5))
        );
        // Input on time resets the clock.
        let mut lock = AutoLock::new(Duration::ZERO, Duration::ZERO);
        assert_eq!(lock.tick(secs(240), secs(240), true, &S), None);
        assert_eq!(lock.tick(secs(480), secs(480), false, &S), None);
    }

    #[test]
    fn locks_after_idle_minutes() {
        let mut l = AutoLock::new(Duration::ZERO, Duration::ZERO);
        for s in 1..300 {
            assert_eq!(l.tick(secs(s), secs(s), false, &S), None);
        }
        assert_eq!(
            l.tick(secs(300), secs(300), false, &S),
            Some(LockReason::Idle(5))
        );
    }

    #[test]
    fn input_restarts_the_idle_clock() {
        let mut l = AutoLock::new(Duration::ZERO, Duration::ZERO);
        assert_eq!(l.tick(secs(240), secs(240), false, &S), None);
        assert_eq!(l.tick(secs(241), secs(241), true, &S), None);
        assert_eq!(l.tick(secs(400), secs(400), false, &S), None);
        let never = WalletSettings {
            auto_lock_minutes: 0,
            lock_on_sleep: false,
        };
        assert_eq!(l.tick(secs(9_000), secs(9_000), false, &never), None);
    }

    #[test]
    fn a_sleep_locks_or_counts_as_idle() {
        let mut l = AutoLock::new(Duration::ZERO, Duration::ZERO);
        // The clock that counts sleep moved an hour, the other a second.
        assert_eq!(
            l.tick(secs(1), secs(3_600), false, &S),
            Some(LockReason::Sleep)
        );
        let no_sleep_lock = WalletSettings {
            lock_on_sleep: false,
            ..S
        };
        let mut l = AutoLock::new(Duration::ZERO, Duration::ZERO);
        assert_eq!(
            l.tick(secs(1), secs(3_600), false, &no_sleep_lock),
            Some(LockReason::Idle(5))
        );
    }

    #[test]
    fn clocks_never_go_back_and_awake_trails_total() {
        let (a1, t1) = clocks();
        let (a2, t2) = clocks();
        assert!(a2 >= a1 && t2 >= t1);
        // Allow a little skew between two separate reads.
        assert!(a2 <= t2 + Duration::from_secs(1));
    }

    #[test]
    fn labels() {
        assert_eq!(WalletSettings::auto_lock_label(0), "Never");
        assert_eq!(WalletSettings::auto_lock_label(15), "After 15 min");
        assert_eq!(WalletSettings::auto_lock_label(240), "After 4 h");
    }
}
