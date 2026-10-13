//! HD wallets on rusty-kaspa's wallet SDK (`kaspa-wallet-core`): wallet files under
//! `~/.x4kas/wallets/`, several open at once, BIP44 accounts with their receive and
//! change chains, address scanning, a UTXO view with freezing, and sends with automatic
//! or manual UTXO selection; backups, auto-lock, send checks and payment links; labels
//! (BIP329), a privacy check, offline signing (PSKB), replace by fee and message signing.

pub mod amount;
pub mod bip329;
pub mod coins;
pub mod commands;
pub mod message;
pub mod meta;
pub mod privacy;
pub mod pskb;
pub mod receive;
mod service;
pub mod settings;
pub mod state;

pub use amount::{AmountUnit, parse_send_amount};
pub use commands::{EstimateGenerations, WalletCommand};
pub use kaspa_wallet_core::prelude::Secret;
pub use meta::{LabelKind, WalletLabels};
pub use privacy::PrivacyReport;
pub use pskb::{PskbOutput, PskbSummary, PskbTransaction};
pub use receive::{GAP_LIMIT, PaymentUri, QrMatrix, address_groups};
pub use service::{
    CoinControl, CreateWallet, DISCOVER_ACCOUNTS, DISCOVER_ADDRESSES, Discovery, FoundAccounts,
    MAX_FEE_RATE, MIN_PASSWORD_CHARS, SendDraft, SendResult, SendTarget, WalletRegistry,
    check_positions, file_name_for, friendly_error, generate_mnemonic, init_storage,
    password_problem, storage_dir, validate_mnemonic,
};
pub use settings::{AUTO_LOCK_CHOICES, AutoLock, LockReason, WalletSettings, clocks};
pub use state::*;

/// The wallets folder's name under the data directory (kept by a reset).
pub const WALLETS_DIR: &str = "wallets";
