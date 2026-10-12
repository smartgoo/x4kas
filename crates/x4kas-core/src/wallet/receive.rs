//! Receiving and checking addresses: `kaspa:` payment links (BIP21 style, the amount in
//! KAS), their QR codes, the gap limit other wallets scan by, and an address split into
//! groups of characters so a swapped one is easy to spot.

use anyhow::{Result, anyhow, bail};
use kaspa_addresses::Address;

use crate::format::{clean_text, format_sompi_exact, parse_kas_to_sompi};

/// The longest label or message a payment link's reader keeps, in characters.
const MAX_LINK_TEXT: usize = 200;

/// The empty addresses in a row most wallets scan past before they stop (BIP44's gap
/// limit): funds sent to an address further on aren't found when the words are
/// restored in one of them.
pub const GAP_LIMIT: u32 = 20;

/// A payment request: an address, and optionally how much and what for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaymentUri {
    pub address: String,
    /// In sompi.
    pub amount: Option<u64>,
    pub label: Option<String>,
    pub message: Option<String>,
}

impl PaymentUri {
    /// The link: the address (which already starts with its `kaspa:` prefix) and the
    /// query, e.g. `kaspa:qr…?amount=12.5&message=Invoice%2042`.
    pub fn to_uri(&self) -> String {
        let mut params = Vec::new();
        if let Some(a) = self.amount.filter(|a| *a > 0) {
            params.push(format!("amount={}", format_sompi_exact(a as i64)));
        }
        if let Some(l) = self.label.as_deref().filter(|l| !l.is_empty()) {
            params.push(format!("label={}", encode(l)));
        }
        if let Some(m) = self.message.as_deref().filter(|m| !m.is_empty()) {
            params.push(format!("message={}", encode(m)));
        }
        if params.is_empty() {
            self.address.clone()
        } else {
            format!("{}?{}", self.address, params.join("&"))
        }
    }

    /// Read a payment link, or a bare address. A required parameter (`req-…`) this
    /// doesn't know makes it fail, as BIP21 asks.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let (address, query) = match text.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (text, None),
        };
        Address::try_from(address).map_err(|e| anyhow!("{address}: {e}"))?;
        let mut uri = PaymentUri {
            address: address.to_string(),
            ..Default::default()
        };
        for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = decode(value)?;
            match key {
                "amount" => {
                    // A link's amount is plain digits and a point: no grouping.
                    if value.contains([',', '_']) {
                        bail!("`{value}` isn't a KAS amount (a link's uses no commas)");
                    }
                    let sompi = parse_kas_to_sompi(&value)
                        .and_then(|v| u64::try_from(v).ok())
                        .filter(|v| *v > 0)
                        .ok_or_else(|| anyhow!("`{value}` isn't a KAS amount"))?;
                    uri.amount = Some(sompi);
                }
                // Shown on the terminal and in the GUI: cleaned of anything that
                // could drive the terminal or reorder what is shown.
                "label" => uri.label = Some(clean_text(&value, MAX_LINK_TEXT)),
                "message" => uri.message = Some(clean_text(&value, MAX_LINK_TEXT)),
                k if k.starts_with("req-") => {
                    bail!("the link requires `{k}`, which isn't supported")
                }
                _ => {}
            }
        }
        Ok(uri)
    }
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = s
                    .get(i + 1..i + 3)
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                    .ok_or_else(|| anyhow!("a bad escape in the link"))?;
                out.push(hex);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| anyhow!("the link isn't UTF-8"))
}

/// An address with its part after the prefix in groups of `size` characters
/// (`kaspa: qr3f 8yh2 …`), to compare by eye.
pub fn address_groups(address: &str, size: usize) -> Vec<String> {
    let (prefix, rest) = match address.split_once(':') {
        Some((p, r)) => (Some(p), r),
        None => (None, address),
    };
    let chars: Vec<char> = rest.chars().collect();
    let mut out: Vec<String> = prefix.map(|p| format!("{p}:")).into_iter().collect();
    out.extend(chars.chunks(size.max(1)).map(|c| c.iter().collect()));
    out
}

/// A QR code's modules, row by row (`true` dark), without the quiet zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    pub width: usize,
    pub dark: Vec<bool>,
}

impl QrMatrix {
    pub fn encode(text: &str) -> Result<Self> {
        let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::M)
            .map_err(|e| anyhow!("QR code: {e}"))?;
        Ok(QrMatrix {
            width: code.width(),
            dark: code
                .to_colors()
                .into_iter()
                .map(|c| c == qrcode::Color::Dark)
                .collect(),
        })
    }

    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        x < self.width && y < self.width && self.dark[y * self.width + x]
    }

    /// The code for a terminal: two rows per line in half blocks, light modules as
    /// the block so it reads on a dark background, with a quiet zone of two modules.
    pub fn to_terminal(&self) -> String {
        const QUIET: isize = 2;
        let w = self.width as isize;
        let light = |x: isize, y: isize| {
            x < 0 || y < 0 || x >= w || y >= w || !self.is_dark(x as usize, y as usize)
        };
        let mut out = String::new();
        let mut y = -QUIET;
        while y < w + QUIET {
            for x in -QUIET..w + QUIET {
                out.push(match (light(x, y), light(x, y + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                });
            }
            out.push('\n');
            y += 2;
        }
        out
    }
}

/// How many receive addresses in a row, at the end of the chain, have never been used:
/// derived up to `last_index`, the last used one being `last_used`.
pub fn unused_tail(last_index: Option<u32>, last_used: Option<u32>) -> u32 {
    match (last_index, last_used) {
        (None, _) => 0,
        (Some(last), Some(used)) => last.saturating_sub(used),
        (Some(last), None) => last + 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "kaspa:qpauqsvk7yf9unexwmxsnmg547mhyga37csh0kj53q6xxgl24ydxjsgzthw5j";

    #[test]
    fn payment_links_round_trip() {
        let uri = PaymentUri {
            address: ADDR.into(),
            amount: Some(1_250_000_000),
            label: Some("Bob's shop".into()),
            message: Some("Invoice #42 & more".into()),
        };
        let text = uri.to_uri();
        assert!(text.starts_with(&format!("{ADDR}?amount=12.5&label=Bob%27s%20shop")));
        assert_eq!(PaymentUri::parse(&text).unwrap(), uri);
        let bare = PaymentUri::parse(ADDR).unwrap();
        assert_eq!(bare.amount, None);
        assert_eq!(bare.to_uri(), ADDR);
    }

    #[test]
    fn bad_links_are_refused() {
        assert!(PaymentUri::parse("kaspa:nonsense").is_err());
        assert!(PaymentUri::parse(&format!("{ADDR}?amount=abc")).is_err());
        assert!(PaymentUri::parse(&format!("{ADDR}?amount=-1")).is_err());
        assert!(PaymentUri::parse(&format!("{ADDR}?amount=0,5")).is_err());
        assert!(PaymentUri::parse(&format!("{ADDR}?amount=1,000")).is_err());
        assert!(PaymentUri::parse(&format!("{ADDR}?req-expires=1")).is_err());
        // Parameters it doesn't know (and doesn't need) are ignored.
        assert!(PaymentUri::parse(&format!("{ADDR}?foo=1&amount=1")).is_ok());
    }

    #[test]
    fn a_links_text_cant_drive_the_terminal() {
        let link = format!("{ADDR}?message=hi%1B%5B8m%0Ato%20kaspa%3Afake&label=a%E2%80%AEb");
        let uri = PaymentUri::parse(&link).unwrap();
        assert_eq!(uri.message.as_deref(), Some("hi [8m to kaspa:fake"));
        assert_eq!(uri.label.as_deref(), Some("ab"));
    }

    #[test]
    fn groups() {
        let g = address_groups("kaspa:abcdefghij", 4);
        assert_eq!(g, ["kaspa:", "abcd", "efgh", "ij"]);
        assert_eq!(address_groups("abcd", 2), ["ab", "cd"]);
    }

    #[test]
    fn qr_codes() {
        let qr = QrMatrix::encode(ADDR).unwrap();
        assert!(qr.width >= 21 && qr.dark.len() == qr.width * qr.width);
        // The finder pattern's corner is dark.
        assert!(qr.is_dark(0, 0));
        let text = qr.to_terminal();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), (qr.width + 4).div_ceil(2));
        assert!(lines.iter().all(|l| l.chars().count() == qr.width + 4));
    }

    #[test]
    fn gaps() {
        assert_eq!(unused_tail(None, None), 0);
        assert_eq!(unused_tail(Some(0), None), 1);
        assert_eq!(unused_tail(Some(25), Some(3)), 22);
        assert_eq!(unused_tail(Some(3), Some(3)), 0);
    }
}
