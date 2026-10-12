# Changelog

Notable changes to x4kas. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- Multiple named watchlists, each with its own alert rules, in the GUI and the CLI.
- Reset the app or resync the index from Settings.
- Configurable index slab size and retention period.
- The index records the stretches it skipped, and queries over them say so.
- Logging with configurable levels, to rolling files for the GUI and stderr for the CLI.
- A Health page with live logs, log file search and resource charts, opened from the top bar.
- HD wallets with accounts, address scanning, a UTXO view and coin control, in the GUI and the CLI.
- Wallet backups: the recovery phrase can be shown again, and keys not yet backed up are flagged.
- Wallets auto-lock after a period without input and when the computer wakes from sleep.
- Checks before sending: own or never-paid addresses, large shares of the balance, high fees, and addresses shown in groups.
- Payment links and QR codes for receiving, and a warning past the gap limit.
- Wallet labels for addresses, transactions and UTXOs, shown across the app and exchanged as BIP329.
- A privacy check before sending: linked addresses and how visible the change is.
- Offline signing with PSKBs, from watch-only accounts.
- Speed up a stuck transaction by replacing it with a higher fee.
- Message signing and verification.
- USD values and amounts entered in USD.
- Wallet history export to CSV, and a UTXO list with filters, sorting, ages and freezing by address.

### Fixed

- Watchlist activity and query alerts, with their read marks, are kept across restarts and connection switches.
- The Kaspa client's warnings and errors no longer print into the CLI's stdout output.
- Quitting on macOS with Cmd+Q, the app menu or the Dock now shuts down cleanly.

## [0.1.0]

First release.

[Unreleased]: https://github.com/smartgoo/x4kas/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/smartgoo/x4kas/releases/tag/v0.1.0
