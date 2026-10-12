//! HD wallets on rusty-kaspa's wallet SDK (`kaspa-wallet-core`): wallet files under
//! `~/.x4kas/wallets/`, several open at once, BIP44 accounts with their receive and
//! change chains, address scanning, a UTXO view with freezing, and sends with automatic
//! or manual UTXO selection.

pub mod coins;
pub mod commands;
pub mod meta;
pub mod receive;
mod service;
pub mod settings;
pub mod state;

pub use commands::{EstimateGenerations, WalletCommand};
pub use kaspa_wallet_core::prelude::Secret;
pub use receive::{GAP_LIMIT, PaymentUri, QrMatrix, address_groups};
pub use service::{
    CoinControl, CreateWallet, SendDraft, SendTarget, WalletRegistry, file_name_for,
    generate_mnemonic, init_storage, storage_dir, validate_mnemonic,
};
pub use settings::{AUTO_LOCK_CHOICES, AutoLock, LockReason, WalletSettings};
pub use state::*;

/// The wallets folder's name under the data directory (kept by a reset).
pub const WALLETS_DIR: &str = "wallets";
