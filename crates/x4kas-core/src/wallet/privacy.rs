//! A send's privacy, as a chain analyst sees it (the same heuristics x4kas's own
//! clustering applies to everyone else): spending several of the wallet's addresses
//! together shows they have one owner, and a change output that stands out (a fresh
//! address of the inputs' type with an odd amount next to a round payment) tells
//! which output came back.

use crate::index::cluster::{CHANGE_THRESHOLD, OutputTrait, change_scores};

/// One output of the send's final transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputFacts {
    pub address: String,
    pub amount: u64,
    /// The address version (pubkey, ECDSA, script hash).
    pub version: u8,
    /// Never seen on chain before (as far as the wallet or the index know).
    pub fresh: bool,
    pub is_change: bool,
}

/// How identifiable a send's change is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeExposure {
    pub address: String,
    pub amount: u64,
    /// 0–100, as the index scores change; from [`CHANGE_THRESHOLD`] on it is linked.
    pub score: u8,
    pub reasons: Vec<&'static str>,
}

impl ChangeExposure {
    pub fn is_obvious(&self) -> bool {
        self.score >= CHANGE_THRESHOLD
    }
}

/// What a send reveals.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrivacyReport {
    /// The wallet's addresses the inputs come from.
    pub input_addresses: Vec<String>,
    /// Whether the index already counts them as one owner (`None` without an index).
    pub already_linked: Option<bool>,
    pub change: Option<ChangeExposure>,
}

impl PrivacyReport {
    /// The report as lines, each with whether it is a warning.
    pub fn lines(&self) -> Vec<(bool, String)> {
        let mut out = Vec::new();
        let n = self.input_addresses.len();
        if n > 1 {
            match self.already_linked {
                Some(true) => out.push((
                    false,
                    format!("Spends from {n} of your addresses, already linked on chain"),
                )),
                _ => out.push((
                    true,
                    format!(
                        "Spends from {n} of your addresses together: anyone can see they have one owner"
                    ),
                )),
            }
        } else if n == 1 {
            out.push((false, "Spends from one of your addresses".into()));
        }
        match &self.change {
            Some(c) if c.is_obvious() => out.push((
                true,
                format!(
                    "The change is easy to spot (score {}): {}. Sending a round amount from exactly \
                     chosen UTXOs, or Max, avoids it",
                    c.score,
                    c.reasons.join(", ")
                ),
            )),
            Some(c) => out.push((
                false,
                format!("The change doesn't stand out (score {})", c.score),
            )),
            None => out.push((false, "No change output".into())),
        }
        out
    }
}

fn round(amount: u64) -> bool {
    amount > 0 && (amount.is_multiple_of(100_000_000) || amount.is_multiple_of(10_000_000))
}

/// Score the change output among the final transaction's outputs.
pub fn change_exposure(
    input_version: Option<u8>,
    outputs: &[OutputFacts],
) -> Option<ChangeExposure> {
    let i = outputs.iter().position(|o| o.is_change)?;
    let traits: Vec<OutputTrait> = outputs
        .iter()
        .map(|o| OutputTrait {
            fresh: o.fresh,
            version: Some(o.version),
            amount: o.amount,
            to_input: false,
        })
        .collect();
    let score = change_scores(input_version, &traits)[i];
    let change = &outputs[i];
    let others: Vec<&OutputFacts> = outputs
        .iter()
        .enumerate()
        .filter(|(j, _)| *j != i)
        .map(|(_, o)| o)
        .collect();
    let mut reasons = Vec::new();
    if outputs.len() == 2 {
        if change.fresh {
            reasons.push("it goes to a fresh address");
        }
        if !round(change.amount) && others.iter().all(|o| round(o.amount)) {
            reasons.push("its amount is odd next to a round payment");
        }
        if input_version == Some(change.version)
            && others.iter().all(|o| o.version != change.version)
        {
            reasons.push("its address type matches the inputs, the payment's doesn't");
        }
        if change.fresh && others.iter().all(|o| !o.fresh) {
            reasons.push("the payment's address was used before");
        }
    }
    Some(ChangeExposure {
        address: change.address.clone(),
        amount: change.amount,
        score,
        reasons,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(amount: u64, fresh: bool, version: u8, is_change: bool) -> OutputFacts {
        OutputFacts {
            address: format!("a{amount}"),
            amount,
            version,
            fresh,
            is_change,
        }
    }

    #[test]
    fn obvious_change() {
        let c = change_exposure(
            Some(0),
            &[
                out(500_000_000, false, 0, false),
                out(123_456, true, 0, true),
            ],
        )
        .unwrap();
        assert!(c.is_obvious());
        assert_eq!(c.reasons.len(), 3);
        let report = PrivacyReport {
            input_addresses: vec!["x".into(), "y".into()],
            already_linked: None,
            change: Some(c),
        };
        assert!(report.lines().iter().all(|(warn, _)| *warn));
    }

    #[test]
    fn subtle_or_no_change() {
        // Both outputs odd and fresh: nothing gives the change away.
        let c = change_exposure(
            Some(0),
            &[out(123_457, true, 0, false), out(123_456, true, 0, true)],
        )
        .unwrap();
        assert!(!c.is_obvious());
        assert!(change_exposure(Some(0), &[out(1, true, 0, false)]).is_none());
        let report = PrivacyReport::default();
        assert_eq!(
            report.lines(),
            vec![(false, "No change output".to_string())]
        );
    }
}
