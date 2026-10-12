//! BIP329 label files: one JSON object per line, `{"type", "ref", "label"}`, the format
//! Sparrow, Electrum and others import and export. A wallet exports its address,
//! transaction and output labels (frozen outputs as `"spendable": false`) and its
//! accounts' names on their xpubs; an import takes the address, transaction and output
//! labels, and freezes the outputs marked unspendable.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use super::meta::{LabelKind, WalletLabels};
use super::state::Outpoint;

/// One line of a BIP329 file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bip329Record {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spendable: Option<bool>,
}

/// The file's text: labels sorted by kind then reference, then the account names.
pub fn export(
    labels: &WalletLabels,
    frozen: &[Outpoint],
    accounts: &[(String, String)],
) -> Result<String> {
    let mut out = String::new();
    let mut push = |r: Bip329Record| -> Result<()> {
        out.push_str(&serde_json::to_string(&r)?);
        out.push('\n');
        Ok(())
    };
    for (txid, label) in &labels.transactions {
        push(Bip329Record {
            kind: "tx".into(),
            reference: txid.clone(),
            label: Some(label.clone()),
            origin: None,
            spendable: None,
        })?;
    }
    for (address, label) in &labels.addresses {
        push(Bip329Record {
            kind: "addr".into(),
            reference: address.clone(),
            label: Some(label.clone()),
            origin: None,
            spendable: None,
        })?;
    }
    let frozen: std::collections::BTreeSet<String> = frozen.iter().map(|o| o.to_string()).collect();
    let mut outputs: std::collections::BTreeSet<&String> = labels.outputs.keys().collect();
    outputs.extend(frozen.iter());
    for outpoint in outputs {
        push(Bip329Record {
            kind: "output".into(),
            reference: outpoint.clone(),
            label: labels.outputs.get(outpoint).cloned(),
            origin: None,
            spendable: frozen.contains(outpoint).then_some(false),
        })?;
    }
    for (xpub, name) in accounts {
        push(Bip329Record {
            kind: "xpub".into(),
            reference: xpub.clone(),
            label: Some(name.clone()),
            origin: None,
            spendable: None,
        })?;
    }
    Ok(out)
}

/// What an import found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bip329Import {
    /// (kind, reference, label) for the labels it carries.
    pub labels: Vec<(LabelKind, String, String)>,
    /// Outputs marked `"spendable": false`, to freeze.
    pub frozen: Vec<Outpoint>,
    /// Lines of a type x4kas keeps no label for (`pubkey`, `input`, `xpub`).
    pub skipped: usize,
}

/// Read a BIP329 file. A line that isn't a record fails it, with its number.
pub fn parse(text: &str) -> Result<Bip329Import> {
    let mut import = Bip329Import::default();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let r: Bip329Record =
            serde_json::from_str(line).map_err(|e| anyhow!("line {}: {e}", n + 1))?;
        let kind = match r.kind.as_str() {
            "addr" => LabelKind::Address,
            "tx" => LabelKind::Transaction,
            "output" => {
                let outpoint: Outpoint = r
                    .reference
                    .parse()
                    .map_err(|e| anyhow!("line {}: {e}", n + 1))?;
                if r.spendable == Some(false) {
                    import.frozen.push(outpoint);
                }
                LabelKind::Output
            }
            _ => {
                import.skipped += 1;
                continue;
            }
        };
        if let Some(label) = r.label.filter(|l| !l.trim().is_empty()) {
            import.labels.push((kind, r.reference, label));
        }
    }
    Ok(import)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(i: u32) -> Outpoint {
        Outpoint {
            txid: "ab".repeat(32),
            index: i,
        }
    }

    #[test]
    fn round_trip() {
        let mut labels = WalletLabels::default();
        labels.set(LabelKind::Transaction, &"cd".repeat(32), "Rent");
        labels.set(LabelKind::Address, "kaspa:qq", "Donations");
        labels.set(LabelKind::Output, &op(1).to_string(), "Cold");
        let text = export(&labels, &[op(2)], &[("kpub1".into(), "Savings".into())]).unwrap();
        assert_eq!(text.lines().count(), 5);
        assert!(text.contains(r#""spendable":false"#));
        let import = parse(&text).unwrap();
        assert_eq!(import.labels.len(), 3);
        assert_eq!(import.frozen, vec![op(2)]);
        assert_eq!(import.skipped, 1);
    }

    #[test]
    fn other_wallets_files() {
        // Sparrow's lines carry an origin and may omit the label.
        let text = format!(
            "{{\"type\":\"output\",\"ref\":\"{}\",\"spendable\":false}}\n\n{{\"type\":\"pubkey\",\"ref\":\"02ab\",\"label\":\"k\"}}\n",
            op(0)
        );
        let import = parse(&text).unwrap();
        assert!(import.labels.is_empty());
        assert_eq!(import.frozen, vec![op(0)]);
        assert!(parse("not json").is_err());
    }
}
