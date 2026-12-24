//! Coin control metadata kept beside a wallet file (`<file>.coins.toml`): the UTXOs
//! each account has frozen, which automatic selection never spends. Not secret, and
//! only x4kas knows it: another wallet opening the same file spends frozen coins.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::state::Outpoint;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinFile {
    /// By account id (hex).
    #[serde(default)]
    pub accounts: BTreeMap<String, AccountCoins>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountCoins {
    /// Frozen outpoints as `txid:index`.
    #[serde(default)]
    pub frozen: BTreeSet<String>,
}

impl CoinFile {
    pub fn path(folder: &Path, file: &str) -> PathBuf {
        folder.join(format!("{file}.coins.toml"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// An account's frozen outpoints. An entry that doesn't read as `txid:index` is an
    /// error, never skipped: a coin silently dropped from the set is one automatic
    /// selection spends although the user froze it.
    pub fn frozen(&self, account: &str) -> Result<BTreeSet<Outpoint>> {
        self.accounts
            .get(account)
            .map(|a| {
                a.frozen
                    .iter()
                    .map(|s| {
                        s.parse().map_err(|e: String| {
                            anyhow::anyhow!("a frozen entry of account {account} is malformed: {e}")
                        })
                    })
                    .collect()
            })
            .unwrap_or_else(|| Ok(BTreeSet::new()))
    }

    /// Freeze (or unfreeze) outpoints of an account.
    pub fn set_frozen(&mut self, account: &str, outpoints: &[Outpoint], frozen: bool) {
        let entry = self.accounts.entry(account.to_string()).or_default();
        for o in outpoints {
            if frozen {
                entry.frozen.insert(o.to_string());
            } else {
                entry.frozen.remove(&o.to_string());
            }
        }
        if entry.frozen.is_empty() {
            self.accounts.remove(account);
        }
    }

    /// Apply `edit` to the file on disk under its lock (keeping what another process
    /// changed) and return the result.
    pub fn update_file(path: &Path, edit: impl FnOnce(&mut CoinFile)) -> Result<CoinFile> {
        crate::config::update_toml_file(path, |text| {
            let mut file: CoinFile = if text.trim().is_empty() {
                CoinFile::default()
            } else {
                toml::from_str(text)?
            };
            edit(&mut file);
            let out = toml::to_string_pretty(&file)?;
            Ok((file, out))
        })
    }
}

/// How long a frozen outpoint must be missing from a synced node's UTXO lists before
/// its freeze mark goes. A mark left on a spent coin costs nothing (an outpoint is
/// never reused), a mark dropped from an unspent one lets automatic selection spend
/// it, so this errs long.
pub const FROZEN_SPENT_AFTER: Duration = Duration::from_secs(30 * 60);
/// And on at least this many such lists.
pub const FROZEN_SPENT_LISTS: u32 = 3;

/// An account's frozen outpoints a synced node's UTXO list lacked: when each first
/// went missing and on how many lists since. One that shows up again starts over.
///
/// Only an outpoint a node's list held at some point while the wallet was open
/// (`seen`) can go missing: the coin file is one per wallet file, and an account has
/// the same id on every network, so the outpoints frozen on mainnet are in the set
/// while the wallet is open on a testnet, whose node never had them. Those keep their
/// marks (as does a coin spent while the wallet was closed, which costs nothing).
#[derive(Debug, Default)]
pub struct FrozenWatch {
    seen: HashSet<Outpoint>,
    missing: HashMap<Outpoint, (Instant, u32)>,
}

impl FrozenWatch {
    /// Note a UTXO list from a node: `synced` whether the node was synced when it gave
    /// it, `present` the outpoints it held. Returns the frozen outpoints now taken as
    /// spent (missing on `FROZEN_SPENT_LISTS` synced lists over `FROZEN_SPENT_AFTER`).
    /// A list from a node not synced proves nothing and starts every count over, and an
    /// outpoint no list ever held is never taken as spent.
    pub fn observe(
        &mut self,
        frozen: &BTreeSet<Outpoint>,
        present: &BTreeSet<Outpoint>,
        synced: bool,
        now: Instant,
    ) -> Vec<Outpoint> {
        self.seen.retain(|o| frozen.contains(o));
        self.seen.extend(frozen.intersection(present).cloned());
        if !synced {
            self.missing.clear();
            return Vec::new();
        }
        self.missing
            .retain(|o, _| frozen.contains(o) && !present.contains(o));
        let mut spent = Vec::new();
        for o in frozen.difference(present) {
            if !self.seen.contains(o) {
                continue;
            }
            let (since, lists) = self.missing.entry(o.clone()).or_insert((now, 0));
            *lists += 1;
            if *lists >= FROZEN_SPENT_LISTS && now.duration_since(*since) >= FROZEN_SPENT_AFTER {
                spent.push(o.clone());
            }
        }
        for o in &spent {
            self.missing.remove(o);
            self.seen.remove(o);
        }
        spent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(i: u32) -> Outpoint {
        Outpoint {
            txid: "cd".repeat(32),
            index: i,
        }
    }

    #[test]
    fn freeze_and_unfreeze_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = CoinFile::path(dir.path(), "w");
        CoinFile::update_file(&path, |f| f.set_frozen("acc", &[op(0), op(1)], true)).unwrap();
        let file = CoinFile::load(&path).unwrap();
        assert_eq!(file.frozen("acc").unwrap().len(), 2);
        CoinFile::update_file(&path, |f| f.set_frozen("acc", &[op(0)], false)).unwrap();
        let file = CoinFile::load(&path).unwrap();
        assert_eq!(file.frozen("acc").unwrap(), [op(1)].into_iter().collect());
        assert!(file.frozen("other").unwrap().is_empty());
    }

    #[test]
    fn a_malformed_frozen_entry_is_an_error_not_a_thawed_coin() {
        let text = format!(
            "[accounts.acc]\nfrozen = [\"{}:0\", \"{}:1x\"]\n",
            "cd".repeat(32),
            "cd".repeat(32)
        );
        let file: CoinFile = toml::from_str(&text).unwrap();
        let err = file.frozen("acc").unwrap_err().to_string();
        assert!(err.contains("malformed"), "{err}");
        // Another account's entries are read on their own.
        assert!(file.frozen("other").unwrap().is_empty());
    }

    #[test]
    fn frozen_mark_goes_only_after_a_sustained_absence_on_a_synced_node() {
        let frozen: BTreeSet<Outpoint> = [op(0), op(1)].into_iter().collect();
        let present: BTreeSet<Outpoint> = [op(1)].into_iter().collect();
        let t0 = Instant::now();
        // A watch that saw both coins on a node's list, as one does while they are unspent.
        let watching = || {
            let mut w = FrozenWatch::default();
            assert!(w.observe(&frozen, &frozen, true, t0).is_empty());
            w
        };
        let mut w = watching();
        // Many lists in quick succession, as a reconnect's refreshes give, never thaw.
        for i in 0..10 {
            let now = t0 + Duration::from_millis(i * 100);
            assert!(w.observe(&frozen, &present, true, now).is_empty());
        }
        // A long absence with too few lists doesn't either.
        let mut w = watching();
        assert!(w.observe(&frozen, &present, true, t0).is_empty());
        let late = t0 + FROZEN_SPENT_AFTER * 2;
        assert!(w.observe(&frozen, &present, true, late).is_empty());
        assert_eq!(w.observe(&frozen, &present, true, late), vec![op(0)]);
        // A node not synced starts over, and so does a list holding it again.
        let mut w = watching();
        w.observe(&frozen, &present, true, t0);
        w.observe(&frozen, &present, true, t0);
        w.observe(&frozen, &present, false, late);
        assert!(w.observe(&frozen, &present, true, late).is_empty());
        let mut w = watching();
        w.observe(&frozen, &present, true, t0);
        w.observe(&frozen, &present, true, t0);
        w.observe(&frozen, &frozen, true, late);
        assert!(w.observe(&frozen, &present, true, late).is_empty());
    }

    #[test]
    fn a_frozen_coin_no_list_ever_held_keeps_its_mark() {
        // Frozen on another network: this node never had it, however long it is asked.
        let frozen: BTreeSet<Outpoint> = [op(0), op(1)].into_iter().collect();
        let present: BTreeSet<Outpoint> = [op(1)].into_iter().collect();
        let t0 = Instant::now();
        let mut w = FrozenWatch::default();
        for i in 0..6 {
            let now = t0 + FROZEN_SPENT_AFTER * i;
            assert!(w.observe(&frozen, &present, true, now).is_empty());
        }
        // The one it did hold goes once it is missing long enough.
        let none = BTreeSet::new();
        let late = t0 + FROZEN_SPENT_AFTER * 10;
        assert!(w.observe(&frozen, &none, true, late).is_empty());
        assert!(w.observe(&frozen, &none, true, late).is_empty());
        let later = late + FROZEN_SPENT_AFTER;
        assert_eq!(w.observe(&frozen, &none, true, later), vec![op(1)]);
    }
}
