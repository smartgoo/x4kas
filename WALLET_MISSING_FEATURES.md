# Wallet: missing features

What the wallet still lacks compared with the best wallets (Sparrow, Electrum, kaspa-ng), by priority. Where rusty-kaspa's wallet SDK already supports something, that is noted.

## P0: security and trust (done)

Implemented: the recovery phrase shown again after the password, backup status and reminders, auto-lock (idle and sleep), checks before sending (own address, never-paid address, large share, high fee, address in groups), the public resolver privacy note, payment links with QR codes, and the gap-limit warning.

## P1: power-user features (done, but batch sends)

Implemented: wallet labels (in the app's label book, BIP329 import and export), the privacy check before sending, USD values and USD amounts, replace by fee, PSKB offline signing, message signing and verification, history export to CSV, and better coin control (UTXO labels, freezing by address, filters and sorting, ages and USD values).

Still open:

- **Batch sends from a CSV file.**

## P2: longer term

- **Multisig accounts:** the SDK has the `kaspa-multisig-standard` account kind.
- **Hardware wallets**, such as the Kaspa Ledger app.

## Testing

Nothing has run against a node yet. A testnet-10 integration suite, marked `#[ignore]`, should cover:

- receiving
- sending
- Max sends
- consolidation
- exact coin control
- reorgs
- a check that the signed transaction matches the reviewed preview
