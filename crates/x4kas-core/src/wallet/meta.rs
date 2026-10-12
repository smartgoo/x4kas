//! What x4kas knows about a wallet beyond the SDK's file, kept beside it
//! (`<file>.meta.toml`): which keys' recovery phrases the user has confirmed writing
//! down. Not secret.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalletMeta {
    /// Keys (their id as hex) whose words were confirmed, with when (ms).
    #[serde(default)]
    pub backed_up: BTreeMap<String, u64>,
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
}
