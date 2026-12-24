//! Signing and verifying messages with an address's key (Kaspa's personal message
//! signing, as kaspa-ng and kaspa-cli do it): a Schnorr signature over the message's
//! personal-message hash, given as hex. Verifying needs only the address, since a
//! Schnorr address carries its x-only public key.

use anyhow::{Result, anyhow, bail};
use kaspa_addresses::{Address, Version};
use kaspa_bip32::secp256k1::XOnlyPublicKey;
use kaspa_wallet_core::message::{PersonalMessage, SignMessageOptions, verify_message};

/// Sign `message` with a private key; the signature as hex.
pub fn sign(message: &str, private_key: &[u8; 32]) -> Result<String> {
    let sig = kaspa_wallet_core::message::sign_message(
        &PersonalMessage(message),
        private_key,
        &SignMessageOptions { no_aux_rand: false },
    )
    .map_err(|e| anyhow!("{e}"))?;
    Ok(sig.iter().map(|b| format!("{b:02x}")).collect())
}

/// Whether `signature` (hex) signs `message` for `address`. `Err` when the inputs can't
/// be checked at all (a bad address, not hex, an ECDSA or script address).
pub fn verify(address: &str, message: &str, signature: &str) -> Result<bool> {
    let address = Address::try_from(address.trim()).map_err(|e| anyhow!("{e}"))?;
    if address.version != Version::PubKey {
        bail!("only Schnorr (kaspa:q…) addresses sign messages");
    }
    let key = XOnlyPublicKey::from_slice(&address.payload).map_err(|e| anyhow!("{e}"))?;
    let signature = signature.trim();
    // ASCII only before slicing by byte: a multi-byte character would be cut in half.
    if !signature.len().is_multiple_of(2) || !signature.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the signature isn't hex");
    }
    let bytes = (0..signature.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&signature[i..i + 2], 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|_| anyhow!("the signature isn't hex"))?;
    Ok(verify_message(&PersonalMessage(message), &bytes, &key).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaspa_addresses::Prefix;
    use kaspa_bip32::secp256k1::{Keypair, SECP256K1, SecretKey};

    #[test]
    fn signs_and_verifies() {
        let secret = [7u8; 32];
        let key = SecretKey::from_slice(&secret).unwrap();
        let (xonly, _) = Keypair::from_secret_key(SECP256K1, &key).x_only_public_key();
        let address =
            Address::new(Prefix::Mainnet, Version::PubKey, &xonly.serialize()).to_string();
        let sig = sign("hello kaspa", &secret).unwrap();
        assert_eq!(sig.len(), 128);
        assert!(verify(&address, "hello kaspa", &sig).unwrap());
        assert!(!verify(&address, "hello kaspa!", &sig).unwrap());
        assert!(verify(&address, "hello kaspa", "zz").is_err());
        assert!(verify("kaspa:nope", "x", &sig).is_err());
        // Text that isn't ASCII is refused, not sliced inside a character.
        for bad in ["a€", "ab…c", "é", "+1"] {
            assert!(verify(&address, "hello kaspa", bad).is_err(), "{bad}");
        }
    }
}
