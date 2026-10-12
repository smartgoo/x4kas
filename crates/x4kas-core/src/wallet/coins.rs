//! Coin control metadata kept beside a wallet file (`<file>.coins.toml`): the UTXOs
//! each account has frozen, which automatic selection never spends. Not secret, and
//! only x4kas knows it: another wallet opening the same file spends frozen coins.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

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

    pub fn frozen(&self, account: &str) -> BTreeSet<Outpoint> {
        self.accounts
            .get(account)
            .map(|a| a.frozen.iter().filter_map(|s| s.parse().ok()).collect())
            .unwrap_or_default()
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

    /// Drop frozen outpoints that are no longer UTXOs of the account.
    pub fn retain_unspent(&mut self, account: &str, unspent: &BTreeSet<Outpoint>) -> bool {
        let Some(entry) = self.accounts.get_mut(account) else {
            return false;
        };
        let before = entry.frozen.len();
        entry
            .frozen
            .retain(|s| s.parse::<Outpoint>().is_ok_and(|o| unspent.contains(&o)));
        let changed = entry.frozen.len() != before;
        if entry.frozen.is_empty() {
            self.accounts.remove(account);
        }
        changed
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
        assert_eq!(file.frozen("acc").len(), 2);
        CoinFile::update_file(&path, |f| f.set_frozen("acc", &[op(0)], false)).unwrap();
        let file = CoinFile::load(&path).unwrap();
        assert_eq!(file.frozen("acc"), [op(1)].into_iter().collect());
        assert!(file.frozen("other").is_empty());
    }

    #[test]
    fn spent_outpoints_are_dropped() {
        let mut f = CoinFile::default();
        f.set_frozen("acc", &[op(0), op(1)], true);
        assert!(f.retain_unspent("acc", &[op(1)].into_iter().collect()));
        assert_eq!(f.frozen("acc"), [op(1)].into_iter().collect());
        assert!(f.retain_unspent("acc", &BTreeSet::new()));
        assert!(f.accounts.is_empty());
    }
}
