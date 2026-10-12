//! The wallets' settings (`~/.x4kas/wallet.toml`): when open wallets lock by themselves.
//! [`AutoLock`] decides when, from the clocks and the user's input; the GUI closes the
//! open wallets then (the CLI's commands never stay open).

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// The idle periods Settings offers, in minutes (0: never).
pub const AUTO_LOCK_CHOICES: [u32; 7] = [0, 1, 5, 15, 30, 60, 240];
/// A wall clock ahead of the monotonic one by this much means the machine slept.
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

/// The idle and sleep clock behind auto-lock: fed every frame with the wall clock (ms),
/// a monotonic clock and whether the user did anything.
#[derive(Debug, Clone)]
pub struct AutoLock {
    wall_ms: u64,
    mono: Duration,
    idle: Duration,
}

impl AutoLock {
    pub fn new(wall_ms: u64, mono: Duration) -> Self {
        AutoLock {
            wall_ms,
            mono,
            idle: Duration::ZERO,
        }
    }

    /// Advance the clocks; `Some` when the open wallets should lock now. A monotonic
    /// clock stands still while the machine sleeps (macOS, Linux) and the wall clock
    /// doesn't, so the gap between them is the sleep, and it counts as idle time too.
    pub fn tick(
        &mut self,
        wall_ms: u64,
        mono: Duration,
        input: bool,
        settings: &WalletSettings,
    ) -> Option<LockReason> {
        let mono_delta = mono.saturating_sub(self.mono);
        let wall_delta = Duration::from_millis(wall_ms.saturating_sub(self.wall_ms));
        self.wall_ms = wall_ms;
        self.mono = mono;
        let slept = wall_delta > mono_delta + SLEEP_GAP;
        if input {
            self.idle = Duration::ZERO;
        } else {
            self.idle += mono_delta.max(wall_delta);
        }
        if slept && settings.lock_on_sleep {
            self.idle = Duration::ZERO;
            return Some(LockReason::Sleep);
        }
        let limit = settings.auto_lock_minutes;
        if limit > 0 && self.idle >= Duration::from_secs(limit as u64 * 60) {
            self.idle = Duration::ZERO;
            return Some(LockReason::Idle(limit));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: WalletSettings = WalletSettings {
        auto_lock_minutes: 5,
        lock_on_sleep: true,
    };

    #[test]
    fn locks_after_idle_minutes() {
        let mut l = AutoLock::new(0, Duration::ZERO);
        for s in 1..300 {
            assert_eq!(l.tick(s * 1000, Duration::from_secs(s), false, &S), None);
        }
        assert_eq!(
            l.tick(300_000, Duration::from_secs(300), false, &S),
            Some(LockReason::Idle(5))
        );
    }

    #[test]
    fn input_restarts_the_idle_clock() {
        let mut l = AutoLock::new(0, Duration::ZERO);
        assert_eq!(l.tick(240_000, Duration::from_secs(240), false, &S), None);
        assert_eq!(l.tick(241_000, Duration::from_secs(241), true, &S), None);
        assert_eq!(l.tick(400_000, Duration::from_secs(400), false, &S), None);
        let never = WalletSettings {
            auto_lock_minutes: 0,
            lock_on_sleep: false,
        };
        assert_eq!(
            l.tick(9_000_000, Duration::from_secs(9_000), false, &never),
            None
        );
    }

    #[test]
    fn a_sleep_locks_or_counts_as_idle() {
        let mut l = AutoLock::new(0, Duration::ZERO);
        // The wall clock moved an hour, the monotonic one a second.
        assert_eq!(
            l.tick(3_600_000, Duration::from_secs(1), false, &S),
            Some(LockReason::Sleep)
        );
        let no_sleep_lock = WalletSettings {
            lock_on_sleep: false,
            ..S
        };
        let mut l = AutoLock::new(0, Duration::ZERO);
        assert_eq!(
            l.tick(3_600_000, Duration::from_secs(1), false, &no_sleep_lock),
            Some(LockReason::Idle(5))
        );
    }

    #[test]
    fn labels() {
        assert_eq!(WalletSettings::auto_lock_label(0), "Never");
        assert_eq!(WalletSettings::auto_lock_label(15), "After 15 min");
        assert_eq!(WalletSettings::auto_lock_label(240), "After 4 h");
    }
}
