//! PSKBs (partially signed Kaspa transaction bundles) for offline signing: a watch-only
//! account builds the unsigned bundle (`WalletRegistry::pskb_create`), a wallet with the
//! key signs it on a machine that never goes online (`pskb_sign`), and a connected one
//! broadcasts it (`pskb_broadcast`). The bundle travels as the SDK's text form
//! (`PSKB…` hex). [`summarize`] says what one does before it is signed or sent.

use anyhow::{Result, anyhow};
use kaspa_addresses::Prefix;
use kaspa_consensus_core::tx::{TransactionInput, UtxoEntry, VerifiableTransaction};
use kaspa_wallet_core::tx::PendingTransaction;
use kaspa_wallet_pskt::bundle::Bundle;
use kaspa_wallet_pskt::prelude::{Inner, PSKT, Signer};

/// What a bundle does, all its transactions together.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PskbSummary {
    pub transactions: usize,
    pub inputs: usize,
    /// Inputs that carry at least one signature.
    pub signed_inputs: usize,
    pub input_total: u64,
    /// The last transaction's outputs (address, sompi): where the bundle ends up paying.
    /// Earlier transactions of a batch only compound into the account.
    pub outputs: Vec<(String, u64)>,
    pub fees: u64,
}

impl PskbSummary {
    pub fn is_signed(&self) -> bool {
        self.inputs > 0 && self.signed_inputs == self.inputs
    }
}

/// Read a bundle's text form.
pub fn parse(text: &str) -> Result<Bundle> {
    Bundle::deserialize(text.trim()).map_err(|e| anyhow!("not a PSKB: {e}"))
}

pub fn to_text(bundle: &Bundle) -> Result<String> {
    bundle.serialize().map_err(|e| anyhow!("{e}"))
}

/// What a bundle spends and pays, addresses in `prefix`'s network.
pub fn summarize(bundle: &Bundle, prefix: Prefix) -> Result<PskbSummary> {
    let mut s = PskbSummary::default();
    for (i, inner) in bundle.iter().enumerate() {
        s.transactions += 1;
        let mut input_total = 0u64;
        for input in &inner.inputs {
            s.inputs += 1;
            if !input.partial_sigs.is_empty() {
                s.signed_inputs += 1;
            }
            let entry = input
                .utxo_entry
                .as_ref()
                .ok_or_else(|| anyhow!("an input has no UTXO entry"))?;
            input_total += entry.amount;
        }
        let output_total: u64 = inner.outputs.iter().map(|o| o.amount).sum();
        s.input_total += input_total;
        s.fees += input_total.saturating_sub(output_total);
        if i + 1 == bundle.0.len() {
            s.outputs = inner
                .outputs
                .iter()
                .map(|o| {
                    let address = kaspa_txscript::extract_script_pub_key_address(
                        &o.script_public_key,
                        prefix,
                    )
                    .map(|a| a.to_string())
                    .unwrap_or_else(|_| "(non-standard script)".into());
                    (address, o.amount)
                })
                .collect();
        }
    }
    Ok(s)
}

/// An unsigned bundle of the generator's transactions.
pub fn from_pending(transactions: &[PendingTransaction]) -> Result<Bundle> {
    let mut bundle = Bundle::new();
    for tx in transactions {
        let signable = tx.signable_transaction();
        let verifiable = signable.as_verifiable();
        let inputs: Vec<(&TransactionInput, &UtxoEntry)> = verifiable.populated_inputs().collect();
        let inner = Inner::try_from((tx.transaction(), inputs)).map_err(|e| anyhow!("{e}"))?;
        bundle.add_pskt(PSKT::<Signer>::from(inner));
    }
    Ok(bundle)
}
