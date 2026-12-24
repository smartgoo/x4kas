//! PSKBs (partially signed Kaspa transaction bundles) for offline signing: a watch-only
//! account builds the unsigned bundle (`WalletRegistry::pskb_create`), a wallet with the
//! key signs it on a machine that never goes online (`pskb_sign`), and a connected one
//! broadcasts it (`pskb_broadcast`). The bundle travels as the SDK's text form
//! (`PSKB…` hex). [`summarize`] says what one does before it is signed or sent.

use anyhow::{Result, anyhow, bail};
use kaspa_addresses::{Address, Prefix};
use kaspa_consensus_core::hashing::sighash_type::SIG_HASH_ALL;
use kaspa_consensus_core::tx::{TransactionInput, UtxoEntry, VerifiableTransaction};
use kaspa_wallet_core::tx::PendingTransaction;
use kaspa_wallet_pskt::bundle::Bundle;
use kaspa_wallet_pskt::prelude::{Inner, PSKT, Signer};

/// One output of a bundle's transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PskbOutput {
    /// The address, `None` for a script that isn't a standard address.
    pub address: Option<String>,
    pub amount: u64,
    /// Whether it pays an address of the account the bundle was read for.
    pub own: bool,
}

impl PskbOutput {
    /// What the output pays, for display: the address, or a placeholder.
    pub fn shown(&self) -> &str {
        self.address.as_deref().unwrap_or(NON_STANDARD)
    }
}

/// How an output without a standard address shows.
pub const NON_STANDARD: &str = "(non-standard script)";

/// One transaction of a bundle.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PskbTransaction {
    pub inputs: usize,
    /// Inputs carrying every signature their script needs (see [`signatures_needed`]).
    pub signed_inputs: usize,
    pub input_total: u64,
    pub outputs: Vec<PskbOutput>,
    pub fee: u64,
}

impl PskbTransaction {
    /// The outputs paying outside the account.
    pub fn external_outputs(&self) -> impl Iterator<Item = &PskbOutput> {
        self.outputs.iter().filter(|o| !o.own)
    }
}

/// What a bundle does, every transaction and every output of each.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PskbSummary {
    pub transactions: Vec<PskbTransaction>,
    pub inputs: usize,
    /// Inputs carrying every signature their script needs: one, or a multisig redeem
    /// script's threshold (see [`signatures_needed`]).
    pub signed_inputs: usize,
    /// Inputs spending an address that isn't the account's.
    pub foreign_inputs: usize,
    pub input_total: u64,
    pub fees: u64,
}

impl PskbSummary {
    pub fn is_signed(&self) -> bool {
        self.inputs > 0 && self.signed_inputs == self.inputs
    }

    /// The outputs paying outside the account, every transaction's: where the bundle
    /// sends money.
    pub fn external_outputs(&self) -> impl Iterator<Item = &PskbOutput> {
        self.transactions.iter().flat_map(|t| t.external_outputs())
    }

    /// Why the account mustn't sign the bundle, if it mustn't: a transaction before the
    /// last paying outside the account (a batch's earlier transactions only compound
    /// into it, so such a bundle wasn't made by this wallet), or inputs it doesn't hold.
    pub fn refusal(&self) -> Option<String> {
        if self.foreign_inputs > 0 {
            return Some(format!(
                "{} of its inputs aren't this account's",
                self.foreign_inputs
            ));
        }
        let last = self.transactions.len().saturating_sub(1);
        for (i, t) in self.transactions.iter().enumerate().take(last) {
            if let Some(o) = t.external_outputs().next() {
                return Some(format!(
                    "transaction {} of {} pays {} outside the account; a batch's earlier \
                     transactions only pay the account itself",
                    i + 1,
                    self.transactions.len(),
                    o.shown()
                ));
            }
        }
        None
    }
}

/// Read a bundle's text form.
pub fn parse(text: &str) -> Result<Bundle> {
    Bundle::deserialize(text.trim()).map_err(|e| anyhow!("not a PSKB: {e}"))
}

pub fn to_text(bundle: &Bundle) -> Result<String> {
    bundle.serialize().map_err(|e| anyhow!("{e}"))
}

/// What a bundle spends and pays, addresses in `prefix`'s network, `own` saying which
/// addresses are the account's. Refuses a bundle the wallet must neither sign nor send:
/// an input without its UTXO entry or with a script that isn't a standard address, a
/// signature hash type other than `SIG_HASH_ALL` (any other leaves the outputs free to
/// change after signing), no outputs, amounts that overflow or outputs worth more than
/// the inputs.
pub fn summarize(
    bundle: &Bundle,
    prefix: Prefix,
    own: impl Fn(&Address) -> bool,
) -> Result<PskbSummary> {
    let mut s = PskbSummary::default();
    if bundle.0.is_empty() {
        bail!("the bundle holds no transactions");
    }
    for (i, inner) in bundle.iter().enumerate() {
        let n = i + 1;
        let mut t = PskbTransaction::default();
        if inner.inputs.is_empty() || inner.outputs.is_empty() {
            bail!("transaction {n} has no inputs or no outputs");
        }
        for input in &inner.inputs {
            t.inputs += 1;
            if input.partial_sigs.len() >= signatures_needed(input.redeem_script.as_deref()) {
                t.signed_inputs += 1;
            }
            if input.sighash_type.to_u8() != SIG_HASH_ALL.to_u8() {
                bail!(
                    "transaction {n} asks for signature hash type {:#04x}, not SIGHASH_ALL: \
                     its outputs could be changed after signing",
                    input.sighash_type.to_u8()
                );
            }
            let entry = input
                .utxo_entry
                .as_ref()
                .ok_or_else(|| anyhow!("transaction {n} has an input without its UTXO entry"))?;
            let address =
                kaspa_txscript::extract_script_pub_key_address(&entry.script_public_key, prefix)
                    .map_err(|_| anyhow!("transaction {n} spends a non-standard script"))?;
            if !own(&address) {
                s.foreign_inputs += 1;
            }
            t.input_total = t
                .input_total
                .checked_add(entry.amount)
                .ok_or_else(|| anyhow!("transaction {n}'s inputs overflow"))?;
        }
        let mut output_total = 0u64;
        for o in &inner.outputs {
            output_total = output_total
                .checked_add(o.amount)
                .ok_or_else(|| anyhow!("transaction {n}'s outputs overflow"))?;
            let (address, is_own) = match kaspa_txscript::extract_script_pub_key_address(
                &o.script_public_key,
                prefix,
            ) {
                Ok(a) => {
                    let is_own = own(&a);
                    (Some(a.to_string()), is_own)
                }
                Err(_) => (None, false),
            };
            t.outputs.push(PskbOutput {
                address,
                amount: o.amount,
                own: is_own,
            });
        }
        t.fee = t
            .input_total
            .checked_sub(output_total)
            .ok_or_else(|| anyhow!("transaction {n} pays out more than it spends"))?;
        s.inputs += t.inputs;
        s.signed_inputs += t.signed_inputs;
        s.input_total = s
            .input_total
            .checked_add(t.input_total)
            .ok_or_else(|| anyhow!("the bundle's inputs overflow"))?;
        s.fees = s
            .fees
            .checked_add(t.fee)
            .ok_or_else(|| anyhow!("the bundle's fees overflow"))?;
        s.transactions.push(t);
    }
    Ok(s)
}

/// How many signatures an input needs: a multisig redeem script's threshold (`OP_m
/// <keys…> OP_n OP_CHECKMULTISIG[ECDSA]`, as `kaspa_txscript::multisig_redeem_script`
/// builds it), else one. A bundle signed by one cosigner of a 2-of-3 account isn't
/// signed; the node would refuse its transactions, a batch's first one already out.
pub fn signatures_needed(redeem_script: Option<&[u8]>) -> usize {
    use kaspa_txscript::opcodes::codes::{Op16, OpCheckMultiSig, OpCheckMultiSigECDSA, OpTrue};
    match redeem_script {
        Some([first, .., last])
            if (OpTrue..=Op16).contains(first)
                && (*last == OpCheckMultiSig || *last == OpCheckMultiSigECDSA) =>
        {
            usize::from(first - OpTrue + 1)
        }
        _ => 1,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_multisig_redeem_script_needs_its_threshold() {
        let keys = [[1u8; 32], [2u8; 32], [3u8; 32]];
        let script = kaspa_txscript::multisig_redeem_script(keys.iter(), 2).unwrap();
        assert_eq!(signatures_needed(Some(&script)), 2);
        let ecdsa = kaspa_txscript::multisig_redeem_script_ecdsa([[4u8; 33]].iter(), 1).unwrap();
        assert_eq!(signatures_needed(Some(&ecdsa)), 1);
        assert_eq!(signatures_needed(None), 1);
        assert_eq!(signatures_needed(Some(&[])), 1);
        assert_eq!(signatures_needed(Some(&[0x51])), 1);
    }
}
