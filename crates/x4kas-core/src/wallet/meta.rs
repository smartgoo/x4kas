//! What x4kas knows about a wallet beyond the SDK's file, kept beside it
//! (`<file>.meta.toml`): which keys' recovery phrases the user has confirmed writing
//! down, and the user's labels for the wallet's addresses, transactions and outputs.
//! Not encrypted: the labels name the wallet's own addresses.
//!
//! It also keeps the addresses the wallet paid (`paid`), for the send form's "never
//! sent to this address before" warning. The SDK's transaction records, where that
//! would otherwise come from, are plain files anyone with access to the folder can add
//! to, so each entry here is sealed with a key derived from the wallet's password
//! (`seal_key`): an entry that doesn't verify is ignored, and a forged one can't silence
//! the warning.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use kaspa_wallet_core::encryption::{argon2_sha256iv_hash, sha256_hash};
use kaspa_wallet_core::prelude::Secret;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalletMeta {
    /// Keys (their id as hex) whose words were confirmed, with when (ms).
    #[serde(default)]
    pub backed_up: BTreeMap<String, u64>,
    #[serde(default)]
    pub labels: WalletLabels,
    /// Written by earlier builds, which seeded `paid` once from the wallet's history
    /// when this was missing. Nothing reads it now: the marker was plain text, so
    /// removing it made the next open trust forged history records. `paid` only ever
    /// grows from the wallet's own sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_since: Option<u64>,
    /// Addresses the wallet paid, each with its seal (hex).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub paid: BTreeMap<String, String>,
}

/// The key that seals a wallet's `paid` addresses, derived from its password (and kept
/// apart from the file's own key by a prefix of its own).
pub fn seal_key(password: &Secret) -> Result<Secret> {
    let mut input = b"x4kas paid-address seal\0".to_vec();
    input.extend_from_slice(password.as_ref());
    let key = argon2_sha256iv_hash(&input, 32).map_err(|e| anyhow::anyhow!("{e}"))?;
    zeroize_vec(&mut input);
    Ok(key)
}

fn zeroize_vec(v: &mut [u8]) {
    for b in v.iter_mut() {
        // SAFETY: a valid, aligned byte of the slice; volatile so it isn't elided.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
}

/// HMAC-SHA256 of `message` under `key` (32 bytes), as hex.
fn seal(key: &Secret, message: &str) -> String {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for (i, k) in key.as_ref().iter().take(64).enumerate() {
        ipad[i] ^= k;
        opad[i] ^= k;
    }
    let mut inner = ipad.to_vec();
    inner.extend_from_slice(message.as_bytes());
    let inner = sha256_hash(&inner);
    let mut outer = opad.to_vec();
    outer.extend_from_slice(inner.as_ref());
    let mac = sha256_hash(&outer);
    zeroize_vec(&mut ipad);
    zeroize_vec(&mut opad);
    zeroize_vec(&mut outer);
    mac.as_ref().iter().map(|b| format!("{b:02x}")).collect()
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
        let label = crate::format::clean_text(label, crate::labels::MAX_LABEL_CHARS);
        let label = label.as_str();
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

    /// Clean every label as `set` would: the file is plain text anyone with access to
    /// it can edit.
    fn clean(&mut self) {
        for map in [
            &mut self.addresses,
            &mut self.transactions,
            &mut self.outputs,
        ] {
            for label in map.values_mut() {
                *label = crate::format::clean_text(label, crate::labels::MAX_LABEL_CHARS);
            }
            map.retain(|_, l| !l.is_empty());
        }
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
            Ok(text) => {
                let mut meta: Self = toml::from_str(&text)?;
                meta.labels.clean();
                Ok(meta)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// The addresses the wallet paid whose seal verifies under `key`.
    pub fn paid(&self, key: &Secret) -> HashSet<String> {
        self.paid
            .iter()
            .filter(|(address, mac)| seal(key, address) == **mac)
            .map(|(address, _)| address.clone())
            .collect()
    }

    /// Record that the wallet paid `addresses`, sealed under `key`.
    pub fn add_paid<'a>(&mut self, key: &Secret, addresses: impl IntoIterator<Item = &'a str>) {
        for a in addresses {
            self.paid.insert(a.to_string(), seal(key, a));
        }
    }

    /// Seal again under `new` what verifies under `old` (a password change), dropping
    /// what doesn't.
    pub fn reseal(&mut self, old: &Secret, new: &Secret) {
        let kept = self.paid(old);
        self.paid.clear();
        self.add_paid(new, kept.iter().map(String::as_str));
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
            meta.labels.clean();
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
    fn paid_addresses_verify_only_under_their_key() {
        let key = seal_key(&Secret::from("correct horse")).unwrap();
        let other = seal_key(&Secret::from("battery staple")).unwrap();
        assert_ne!(key.as_ref(), other.as_ref());
        let mut meta = WalletMeta::default();
        meta.add_paid(&key, ["kaspa:qa", "kaspa:qb"]);
        // A forged entry, and a genuine seal moved to another address.
        meta.paid.insert("kaspa:qevil".into(), "00".repeat(32));
        let moved = meta.paid["kaspa:qa"].clone();
        meta.paid.insert("kaspa:qevil2".into(), moved);
        let paid = meta.paid(&key);
        assert_eq!(paid.len(), 2);
        assert!(paid.contains("kaspa:qa") && paid.contains("kaspa:qb"));
        assert!(meta.paid(&other).is_empty());
        // A password change keeps the genuine ones only.
        meta.reseal(&key, &other);
        assert_eq!(meta.paid(&other).len(), 2);
        assert_eq!(meta.paid.len(), 2);
        assert!(meta.paid(&key).is_empty());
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
