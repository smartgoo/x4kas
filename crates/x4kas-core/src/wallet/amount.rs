//! Amounts typed for a send, in KAS or in USD at a price, as sompi: one reading for the
//! GUI's send form and the CLI's arguments.

use anyhow::{Result, anyhow};

use crate::format::{parse_kas_to_sompi, parse_usd, usd_to_sompi};

/// What a typed amount is in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AmountUnit {
    Kas,
    /// USD at the price per KAS, `None` while no price is known.
    Usd(Option<f64>),
}

/// A typed amount as a positive number of sompi, or why it isn't one.
pub fn parse_send_amount(text: &str, unit: AmountUnit) -> Result<u64> {
    let text = text.trim();
    match unit {
        AmountUnit::Kas => {
            let sompi =
                parse_kas_to_sompi(text).ok_or_else(|| anyhow!("`{text}` isn't a KAS amount"))?;
            u64::try_from(sompi)
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| anyhow!("`{text}`: the amount must be positive"))
        }
        AmountUnit::Usd(price) => {
            let usd = parse_usd(text).ok_or_else(|| {
                anyhow!("`{text}` isn't a positive USD amount (digits and a point, e.g. 12.50)")
            })?;
            let price = price
                .filter(|p| *p > 0.0)
                .ok_or_else(|| anyhow!("no USD price yet: enter the amount in KAS"))?;
            usd_to_sompi(usd, price).ok_or_else(|| anyhow!("`{text}`: the amount must be positive"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kas_amounts() {
        assert_eq!(
            parse_send_amount(" 1.5 ", AmountUnit::Kas).unwrap(),
            150_000_000
        );
        assert!(parse_send_amount("0", AmountUnit::Kas).is_err());
        assert!(parse_send_amount("-1", AmountUnit::Kas).is_err());
        assert!(parse_send_amount("abc", AmountUnit::Kas).is_err());
    }

    #[test]
    fn usd_amounts_need_a_price() {
        assert_eq!(
            parse_send_amount("$10", AmountUnit::Usd(Some(0.1))).unwrap(),
            10_000_000_000
        );
        let e = parse_send_amount("10", AmountUnit::Usd(None)).unwrap_err();
        assert!(e.to_string().contains("no USD price"), "{e}");
        assert!(parse_send_amount("0", AmountUnit::Usd(Some(0.1))).is_err());
    }
}
