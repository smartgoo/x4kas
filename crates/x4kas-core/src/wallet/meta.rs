//! What x4kas knows about a wallet beyond the SDK's file, kept beside it
//! (`<file>.meta.toml`): which keys' recovery phrases the user has confirmed writing
//! down, and the user's labels for the wallet's addresses, transactions and outputs.
//! Not encrypted: the labels name the wallet's own addresses.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalletMeta {
    /// Keys (their id as hex) whose words were confirmed, with when (ms).
    #[serde(default)]
    pub backed_up: BTreeMap<String, u64>,
    #[serde(default)]
    pub labels: WalletLabels,
}

/// What a wallet label is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LabelKind {
    /// One of the wallet's addresses.
    Address,
    /// A transaction, by id.
    Transaction,
    /// An output (a UTXO), as `txid:index`.
    Output,
}

impl LabelKind {
    pub fn label(self) -> &'static str {
        match self {
            LabelKind::Address => "address",
            LabelKind::Transaction => "transaction",
            LabelKind::Output => "output",
        }
    }
}

impl std::str::FromStr for LabelKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "addr" | "address" => Ok(LabelKind::Address),
            "tx" | "transaction" => Ok(LabelKind::Transaction),
            "output" | "utxo" => Ok(LabelKind::Output),
            _ => Err(format!(
                "`{s}` isn't a label kind (address, transaction, output)"
            )),
        }
    }
}

/// The user's labels in a wallet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalletLabels {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub addresses: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transactions: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, String>,
}

impl WalletLabels {
    fn map(&self, kind: LabelKind) -> &BTreeMap<String, String> {
        match kind {
            LabelKind::Address => &self.addresses,
            LabelKind::Transaction => &self.transactions,
            LabelKind::Output => &self.outputs,
        }
    }

    fn map_mut(&mut self, kind: LabelKind) -> &mut BTreeMap<String, String> {
        match kind {
            LabelKind::Address => &mut self.addresses,
            LabelKind::Transaction => &mut self.transactions,
            LabelKind::Output => &mut self.outputs,
        }
    }

    pub fn get(&self, kind: LabelKind, key: &str) -> Option<&str> {
        self.map(kind).get(key).map(String::as_str)
    }

    /// Set a label, or with an empty one remove it.
    pub fn set(&mut self, kind: LabelKind, key: &str, label: &str) {
        let label = label.trim();
        if label.is_empty() {
            self.map_mut(kind).remove(key.trim());
        } else {
            self.map_mut(kind)
                .insert(key.trim().to_string(), label.to_string());
        }
    }

    pub fn len(&self) -> usize {
        self.addresses.len() + self.transactions.len() + self.outputs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl WalletMeta {
    pub fn path(folder: &Path, file: &str) -> PathBuf {
        folder.join(format!("{file}.meta.toml"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn is_backed_up(&self, key: &str) -> bool {
        self.backed_up.contains_key(key)
    }

    /// Apply `edit` to the file on disk under its lock and return the result.
    pub fn update_file(path: &Path, edit: impl FnOnce(&mut WalletMeta)) -> Result<WalletMeta> {
        crate::config::update_toml_file(path, |text| {
            let mut meta: WalletMeta = if text.trim().is_empty() {
                WalletMeta::default()
            } else {
                toml::from_str(text)?
            };
            edit(&mut meta);
            let out = toml::to_string_pretty(&meta)?;
            Ok((meta, out))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_marks_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = WalletMeta::path(dir.path(), "w");
        assert!(!WalletMeta::load(&path).unwrap().is_backed_up("k"));
        WalletMeta::update_file(&path, |m| {
            m.backed_up.insert("k".into(), 1);
        })
        .unwrap();
        let meta = WalletMeta::load(&path).unwrap();
        assert!(meta.is_backed_up("k") && !meta.is_backed_up("other"));
    }

    #[test]
    fn labels_set_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = WalletMeta::path(dir.path(), "w");
        WalletMeta::update_file(&path, |m| {
            m.labels.set(LabelKind::Transaction, "ab", " Rent ");
            m.labels.set(LabelKind::Output, "ab:0", "cold");
        })
        .unwrap();
        let mut meta = WalletMeta::load(&path).unwrap();
        assert_eq!(meta.labels.get(LabelKind::Transaction, "ab"), Some("Rent"));
        assert_eq!(meta.labels.len(), 2);
        meta.labels.set(LabelKind::Output, "ab:0", "");
        assert_eq!(meta.labels.get(LabelKind::Output, "ab:0"), None);
        assert_eq!("tx".parse::<LabelKind>(), Ok(LabelKind::Transaction));
    }
}
