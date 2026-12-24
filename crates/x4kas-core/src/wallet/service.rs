//! The open wallets and everything done with them. Each open wallet is an SDK [`Wallet`]
//! with its own wRPC client to the node x4kas is connected to: the SDK's UTXO processor
//! disconnects its client when a node check fails (no UTXO index, another network), which
//! must never take down the app's own connection.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::TryStreamExt;
use kaspa_addresses::{Address, Prefix};
use kaspa_bip32::{AddressType, Language, Mnemonic, WordCount};
use kaspa_consensus_core::constants::MAX_SOMPI;
use kaspa_consensus_core::network::NetworkId;
use kaspa_wallet_core::account::Account;
use kaspa_wallet_core::account::descriptor::{AccountDescriptorProperty, AccountDescriptorValue};
use kaspa_wallet_core::derivation::build_derivate_path;
use kaspa_wallet_core::events::{Events, SyncState};
use kaspa_wallet_core::prelude::{
    AccountCreateArgs, AccountCreateArgsBip32, AccountCreateArgsBip32Watch, AccountId,
    EncryptionKind, Fees, PaymentDestination, PaymentOutput, PaymentOutputs, PrvKeyDataArgs,
    PrvKeyDataCreateArgs, PrvKeyDataId, Secret, TransactionRecord, Wallet, WalletCreateArgs,
};
use kaspa_wallet_core::rpc::{DynRpcApi, Rpc};
use kaspa_wallet_core::storage::keydata::{PrvKeyDataVariant, PrvKeyDataVariantKind};
use kaspa_wallet_core::storage::transaction::TransactionData;
use kaspa_wallet_core::storage::{Binding, TransactionKind};
use kaspa_wallet_core::tx::{
    Generator, GeneratorSettings, GeneratorSummary, PendingTransaction, Signer,
};
use kaspa_wallet_core::utxo::{
    Maturity, NetworkParams, UtxoEntryReference, UtxoEntryReferenceExtension,
};
use kaspa_wrpc_client::prelude::{
    ConnectOptions, ConnectStrategy, KaspaRpcClient, Resolver, WrpcEncoding,
};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use workflow_core::channel::MultiplexerChannel;

use super::coins::{CoinFile, FrozenWatch};
use super::meta::{LabelKind, WalletMeta, seal_key};
use super::privacy::{OutputFacts, PrivacyReport, change_exposure};
use super::receive::{GAP_LIMIT, unused_tail};
use super::state::PskbDone;
use super::state::*;
use crate::app::App;
use crate::controller::RemoteTarget;
use crate::index::IndexStore;

mod labels;
mod privacy;
mod rbf;
mod signing;

/// How long a refresh waits for more events before rebuilding the views.
const REFRESH_DEBOUNCE: Duration = Duration::from_millis(400);
/// How a "Max" send's search first steps down from a consolidation's amount (doubling).
const MAX_SEARCH_STEP_SOMPI: u64 = 1_000;
/// The most generator runs a "Max" send's search makes.
const MAX_SEARCH_RUNS: usize = 64;
/// How long a one-off connection (account discovery) may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How deep both chains are derived before signing a PSKB, whose inputs may sit on
/// addresses the (offline) signing wallet never derived itself.
const PSKB_SIGN_DEPTH: u32 = 1_000;

/// The highest address index a wallet file may give an account's chain. The indexes
/// sit in the file's plain header, outside its encryption: one set absurdly high would
/// make the SDK derive millions of addresses on open (a hang), or send change where a
/// restore from the words never looks. No real wallet comes near it.
pub const MAX_ADDRESS_INDEX: u32 = 100_000;

/// The folder of the wallet files.
pub fn storage_dir() -> PathBuf {
    crate::config::data_dir().join(super::WALLETS_DIR)
}

/// Point the wallet SDK at [`storage_dir`]. Call once, first thing in `main`, before the
/// runtime starts: the SDK keeps the folder in a global.
///
/// A failure is remembered ([`check_storage`]): the SDK's folder is then still its
/// default, `~/.kaspa`, where kaspa-ng and kaspa-cli keep their wallets, and nothing
/// here may list, open or create a wallet file there.
pub fn init_storage() -> Result<()> {
    let dir = storage_dir();
    let set = std::fs::create_dir_all(&dir)
        .with_context(|| format!("create {}", dir.display()))
        .and_then(|()| {
            let folder = dir.to_string_lossy().to_string();
            // SAFETY: called once from `main` before any thread or wallet exists.
            unsafe { kaspa_wallet_core::storage::local::set_default_storage_folder(folder) }
                .map_err(|e| anyhow!("{e}"))
        });
    let _ = STORAGE.set(set.as_ref().map(|_| ()).map_err(|e| format!("{e:#}")));
    set
}

/// How [`init_storage`] went, once it ran.
static STORAGE: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();

/// An error while the SDK's folder couldn't be set to [`storage_dir`]; checked before
/// every use of the SDK's store.
fn check_storage() -> Result<()> {
    match STORAGE.get() {
        Some(Err(e)) => bail!(
            "the wallets folder couldn't be set up ({e}), so wallets are off until x4kas \
             is restarted"
        ),
        _ => Ok(()),
    }
}

/// The fewest characters a new wallet password may have. The SDK derives the file's key
/// with Argon2 at its default cost and a salt made from the password itself (no salt of
/// the file's own), so a copied wallet file is only as safe as its password is long.
pub const MIN_PASSWORD_CHARS: usize = 10;

/// What is wrong with a new wallet password, if anything.
pub fn password_problem(password: &str) -> Option<String> {
    let chars: Vec<char> = password.chars().collect();
    if chars.len() < MIN_PASSWORD_CHARS {
        return Some(format!(
            "The password needs at least {MIN_PASSWORD_CHARS} characters"
        ));
    }
    let distinct: HashSet<char> = chars.iter().copied().collect();
    if distinct.len() < 4 {
        return Some("The password repeats too few characters to be safe".to_string());
    }
    None
}

fn check_new_password(secret: &Secret) -> Result<()> {
    let text = std::str::from_utf8(secret.as_ref())
        .map_err(|_| anyhow!("the password isn't valid text"))?;
    match password_problem(text) {
        Some(p) => bail!("{p}"),
        None => Ok(()),
    }
}

/// A file name for a new wallet from its title: lowercase letters, digits and dashes.
pub fn file_name_for(title: &str) -> String {
    let mut out = String::new();
    for c in title.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() { "wallet".into() } else { out }
}

/// A new random mnemonic.
pub fn generate_mnemonic(words: u8) -> Result<String> {
    let count = if words == 24 {
        WordCount::Words24
    } else {
        WordCount::Words12
    };
    let m = Mnemonic::random(count, Language::English).map_err(|e| anyhow!("{e}"))?;
    Ok(m.phrase().to_string())
}

/// Which words of a `words`-word mnemonic to ask back to check a backup: three (or
/// every word of a shorter one) at random, by 0-based position, in order.
pub fn check_positions(words: usize) -> Vec<usize> {
    use std::hash::{BuildHasher, RandomState};
    // RandomState is seeded from the OS: enough to pick which words to ask.
    let seed = RandomState::new();
    let mut picked: Vec<usize> = Vec::new();
    let mut n = 0u64;
    while picked.len() < 3.min(words) {
        let p = (seed.hash_one(n) % words as u64) as usize;
        if !picked.contains(&p) {
            picked.push(p);
        }
        n += 1;
    }
    picked.sort_unstable();
    picked
}

/// Whether a phrase is a valid BIP39 mnemonic (words, checksum).
pub fn validate_mnemonic(phrase: &str) -> Result<()> {
    Mnemonic::new(normalize_phrase(phrase), Language::English)
        .map(|_| ())
        .map_err(|e| anyhow!("not a valid mnemonic: {e}"))
}

fn normalize_phrase(phrase: &str) -> String {
    phrase
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// How the inputs of a send are picked.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CoinControl {
    /// The SDK's selection over every mature UTXO not frozen.
    #[default]
    Auto,
    /// Exactly these UTXOs (frozen or not): the send fails if they don't cover it.
    Exactly(Vec<Outpoint>),
    /// These first, then automatic selection over the rest.
    Prefer(Vec<Outpoint>),
}

impl CoinControl {
    pub fn selected(&self) -> &[Outpoint] {
        match self {
            CoinControl::Auto => &[],
            CoinControl::Exactly(s) | CoinControl::Prefer(s) => s,
        }
    }
}

/// Where a send goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendTarget {
    /// One or more outputs, amounts in sompi.
    Outputs(Vec<(String, u64)>),
    /// Everything the inputs hold, minus the fees, to one address.
    Max(String),
    /// Everything the inputs hold back to the account's own change address (compounding).
    Consolidate,
}

/// The highest fee rate a send or replacement takes, in sompi per gram: far past any
/// the network has needed, so a typo ("1e9") fails instead of paying everything as fees.
pub const MAX_FEE_RATE: f64 = 100_000.0;

/// How many addresses per chain a discovery checks in each account.
pub const DISCOVER_ADDRESSES: u32 = 100;
/// How many unused accounts in a row end a discovery.
pub const DISCOVER_ACCOUNTS: u32 = 10;

/// What [`WalletRegistry::discover`] found, and how far it looked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Discovery {
    /// The last account index with funds now (or history in the address index).
    pub last_used: Option<u32>,
    /// Account indexes `0..accounts_searched` were checked.
    pub accounts_searched: u32,
    pub addresses_per_chain: u32,
    /// Whether the address index's history counted (else only UTXOs held now).
    pub history_checked: bool,
}

/// What [`WalletRegistry::find_accounts`] found on a key, and the accounts it created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundAccounts {
    pub discovery: Discovery,
    /// The account indexes created, ascending (none when the wallet had them all).
    pub created: Vec<u64>,
}

impl FoundAccounts {
    /// The outcome in a line, for the user.
    pub fn summary(&self) -> String {
        match (self.discovery.last_used, self.created.as_slice()) {
            (None, _) => "No used account found".to_string(),
            (Some(last), []) => {
                format!("Accounts are used up to {last}: the wallet has them all")
            }
            (Some(last), created) => format!(
                "Accounts are used up to {last}: created {}",
                created
                    .iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

impl Discovery {
    /// What was searched, for the user: funds past it aren't found.
    pub fn searched(&self) -> String {
        format!(
            "accounts 0–{}, addresses 0–{} of each chain, {}",
            self.accounts_searched.saturating_sub(1),
            self.addresses_per_chain.saturating_sub(1),
            if self.history_checked {
                "by their balance and the address index's history"
            } else {
                "by their balance now (an emptied account counts as unused)"
            }
        )
    }
}

/// What [`WalletRegistry::send`] submitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendResult {
    /// The transactions accepted, in order.
    pub txids: Vec<String>,
    pub fees: u64,
    pub amount: u64,
    /// Why a later transaction of a batch wasn't accepted, its earlier ones being out.
    pub error: Option<String>,
}

/// A send as the user drafted it (no secrets).
#[derive(Debug, Clone, PartialEq)]
pub struct SendDraft {
    pub account: String,
    pub target: SendTarget,
    /// Sompi per gram of mass; `None` for the SDK's default (the minimum).
    pub fee_rate: Option<f64>,
    /// An extra fee on the final transaction, in sompi.
    pub priority_fee: u64,
    pub payload: Option<Vec<u8>>,
    pub coins: CoinControl,
}

/// What [`WalletRegistry::create`] makes.
pub struct CreateWallet {
    pub title: String,
    pub wallet_secret: Secret,
    pub mnemonic: Secret,
    /// The BIP39 passphrase, which the SDK calls the payment secret.
    pub passphrase: Option<Secret>,
    /// How many HD accounts to create (indices `0..accounts`, from a discovery).
    pub accounts: u32,
    /// Whether the user confirmed writing the words down (or typed them in).
    pub backed_up: bool,
}

impl std::fmt::Debug for CreateWallet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateWallet")
            .field("title", &self.title)
            .field("accounts", &self.accounts)
            .field("backed_up", &self.backed_up)
            .finish_non_exhaustive()
    }
}

struct Handle {
    wallet: Arc<Wallet>,
    client: StdMutex<Option<Arc<KaspaRpcClient>>>,
    /// Held while the wallet is open, so no other x4kas process opens the file.
    _lock: std::fs::File,
    events: StdMutex<Option<JoinHandle<()>>>,
    network: NetworkId,
    /// Whether `Wallet::start` ran (its `stop` waits for a task that must be running).
    started: std::sync::atomic::AtomicBool,
    /// What each account's history says (by account id), read incrementally.
    facts: tokio::sync::Mutex<HashMap<String, HistoryFacts>>,
    /// Held while the wallet is bound to a node or closed, so a connection switch and a
    /// close never interleave (two clients, or a processor left running).
    binding: tokio::sync::Mutex<()>,
    /// Per account, the frozen outpoints a synced node's UTXO lists lacked: one missing
    /// long enough is spent, and its freeze mark goes (`FrozenWatch::observe`).
    unseen_frozen: StdMutex<HashMap<String, FrozenWatch>>,
    /// The key sealing the meta file's `paid` addresses (`meta::seal_key`), from the
    /// password the wallet was opened with.
    seal: StdMutex<Secret>,
}

/// What an account's transaction records say about addresses: the account's own that
/// received something. (The addresses it paid are never taken from the records, which
/// are plain files: `WalletMeta::paid` keeps those, sealed.)
#[derive(Debug, Clone, Default)]
struct HistoryFacts {
    /// The records read so far.
    seen: HashSet<kaspa_consensus_core::tx::TransactionId>,
    received_on: HashSet<String>,
}

impl HistoryFacts {
    fn absorb(&mut self, record: &TransactionRecord) {
        let entries = match record.transaction_data() {
            TransactionData::Reorg { .. } => return,
            TransactionData::Incoming { utxo_entries, .. }
            | TransactionData::External { utxo_entries, .. }
            | TransactionData::Stasis { utxo_entries, .. }
            | TransactionData::Change { utxo_entries, .. }
            | TransactionData::Outgoing { utxo_entries, .. }
            | TransactionData::Batch { utxo_entries, .. }
            | TransactionData::TransferOutgoing { utxo_entries, .. }
            | TransactionData::TransferIncoming { utxo_entries, .. } => utxo_entries,
        };
        for u in entries {
            if let Some(a) = &u.address {
                self.received_on.insert(a.to_string());
            }
        }
    }
}

impl Handle {
    /// The node the wallet talks to, or an error when it isn't connected.
    fn connected_rpc(&self) -> Result<Arc<DynRpcApi>> {
        match self.wallet.try_rpc_api() {
            Some(api) if self.wallet.is_connected() => Ok(api),
            _ => bail!("the wallet isn't connected to a node"),
        }
    }

    async fn stop(&self) {
        if self
            .started
            .swap(false, std::sync::atomic::Ordering::SeqCst)
            && let Err(e) = self.wallet.stop().await
        {
            tracing::debug!("wallet stop: {e}");
        }
    }
}

/// An account's send lock, held (`WalletRegistry::lock_sends`).
type SendGuard = tokio::sync::OwnedMutexGuard<()>;

/// A generator over a draft's inputs.
struct Built {
    generator: Generator,
    /// What the candidate inputs hold.
    total: u64,
    /// The candidate inputs, in the order the generator takes them.
    order: Vec<Outpoint>,
    /// The change address the generator pays.
    change: Address,
}

/// A generator run to its end.
struct Generated {
    summary: GeneratorSummary,
    transactions: Vec<PendingTransaction>,
    /// The account's UTXOs the transactions spend, in the generator's order.
    inputs: Vec<Outpoint>,
    /// The final transaction's outputs but its change (address, sompi): what the send
    /// pays.
    payments: Vec<(String, u64)>,
}

/// The fee setting of a generator. The SDK refuses any but `Fees::None` for a sweep to
/// the change address (it pays its network fees from what it sweeps), so a
/// consolidation carries no priority fee.
fn fees_for(destination: &PaymentDestination, priority_fee: u64) -> Result<Fees> {
    Ok(match destination {
        PaymentDestination::Change if priority_fee > 0 => {
            bail!("a consolidation can't carry a priority fee")
        }
        PaymentDestination::Change => Fees::None,
        PaymentDestination::PaymentOutputs(_) => Fees::SenderPays(priority_fee),
    })
}

/// How a send generated for signing differs from the one reviewed, if it does.
fn review_mismatch(reviewed: &SendPreview, generated: &SendPreview) -> Option<String> {
    let kas = crate::format::format_sompi_exact;
    if generated.amount != reviewed.amount {
        return Some(format!(
            "amount {} KAS, reviewed {} KAS",
            kas(generated.amount as i64),
            kas(reviewed.amount as i64)
        ));
    }
    if generated.fees != reviewed.fees {
        return Some(format!(
            "fees {} KAS, reviewed {} KAS",
            kas(generated.fees as i64),
            kas(reviewed.fees as i64)
        ));
    }
    if generated.transactions != reviewed.transactions {
        return Some(format!(
            "{} transactions, reviewed {}",
            generated.transactions, reviewed.transactions
        ));
    }
    if generated.payments != reviewed.payments {
        return Some("other destinations or amounts".to_string());
    }
    let a: BTreeSet<&Outpoint> = generated.inputs.iter().collect();
    let b: BTreeSet<&Outpoint> = reviewed.inputs.iter().collect();
    (a != b).then(|| "other inputs".to_string())
}

/// The largest amount in `1..total` that `leftover` says fits (`Some`: what it leaves
/// over as change), searched from `start`. A leftover is tried on top of the payment;
/// one of 0 may still hide change the generator added to the fees (too small for an
/// output), so the search goes on up until it brackets the largest amount that fits.
async fn search_max<F, Fut>(total: u64, start: u64, mut leftover: F) -> Result<u64>
where
    F: FnMut(u64) -> Fut,
    Fut: std::future::Future<Output = Result<Option<u64>>>,
{
    // The largest amount known to fit, and the smallest known not to (the fees are
    // never zero, so the whole total doesn't).
    let mut fits: Option<u64> = None;
    let mut fails = total;
    let mut up = MAX_SEARCH_STEP_SOMPI;
    let mut down = MAX_SEARCH_STEP_SOMPI;
    let mut amount = start.clamp(1, total.saturating_sub(1).max(1));
    for _ in 0..MAX_SEARCH_RUNS {
        match leftover(amount).await? {
            Some(left) => {
                fits = Some(amount);
                let next = if left > 0 {
                    amount + left
                } else {
                    let next = amount.saturating_add(up);
                    up = up.saturating_mul(2);
                    next
                };
                amount = if next < fails {
                    next
                } else {
                    amount + (fails - amount) / 2
                };
            }
            None => {
                fails = amount;
                amount = match fits {
                    Some(f) => f + (fails - f) / 2,
                    None => {
                        let next = fails.saturating_sub(down);
                        down = down.saturating_mul(2);
                        next
                    }
                };
            }
        }
        if amount == 0 {
            bail!("the inputs don't cover the fees");
        }
        // Converged: nothing between what fits and what doesn't.
        if let Some(f) = fits
            && amount <= f
        {
            return Ok(f);
        }
    }
    fits.ok_or_else(|| anyhow!("couldn't fit a max send to the inputs"))
}

/// A reviewed draft with its inputs, and a "Max" send's amount, fixed: what generates
/// the reviewed transactions again.
fn pinned(draft: &SendDraft, reviewed: &SendPreview) -> SendDraft {
    SendDraft {
        coins: CoinControl::Exactly(reviewed.inputs.clone()),
        target: match &draft.target {
            SendTarget::Max(a) => SendTarget::Outputs(vec![(a.clone(), reviewed.amount)]),
            t => t.clone(),
        },
        ..draft.clone()
    }
}

/// The open wallets (owned by the controller, shared with its wallet tasks).
pub struct WalletRegistry {
    app: Arc<RwLock<App>>,
    folder: PathBuf,
    open: StdMutex<HashMap<String, Arc<Handle>>>,
    /// The node the wallets talk to and its network.
    target: StdMutex<Option<RemoteTarget>>,
    /// The network a wallet opened offline uses (the last connection's).
    default_network: StdMutex<String>,
    request_seq: std::sync::atomic::AtomicU64,
    /// One per account sending (`<file>/<account>`): see [`WalletRegistry::send_lock`].
    send_locks: StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The address index, for a send's privacy check: weak, so the registry never
    /// keeps the store open after the controller lets it go.
    index: StdMutex<Option<std::sync::Weak<IndexStore>>>,
}

/// Refuse a wallet file whose accounts' address indexes (unencrypted) are past
/// `MAX_ADDRESS_INDEX`.
async fn check_address_indexes(wallet: &Arc<Wallet>) -> Result<()> {
    let store = wallet.store().as_account_store().map_err(err)?;
    let mut accounts = store.iter(None).await.map_err(err)?;
    while let Some((account, meta)) = accounts.try_next().await.map_err(err)? {
        let Some(indexes) = meta.and_then(|m| m.address_derivation_indexes()) else {
            continue;
        };
        let highest = indexes.receive().max(indexes.change());
        if highest > MAX_ADDRESS_INDEX {
            bail!(
                "the wallet file gives account {} an address index of {highest}, far past any \
                 real use (the limit is {MAX_ADDRESS_INDEX}): the file may have been tampered \
                 with. Not opening it; restore the wallet from its recovery words, or from \
                 its `.wallet.bak` copy",
                account.id
            );
        }
    }
    Ok(())
}

fn err(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{}", friendly_error(&e.to_string()))
}

/// An SDK error in the user's words where its own are technical: a wrong password
/// comes back as "Unable to decrypt".
/// Whether `bytes` parse as a whole wallet file of the SDK's.
fn reads_as_wallet_file(bytes: &[u8]) -> bool {
    <kaspa_wallet_core::storage::local::WalletStorage as borsh::BorshDeserialize>::try_from_slice(
        bytes,
    )
    .is_ok()
}

pub fn friendly_error(text: &str) -> String {
    if text.contains("Unable to decrypt") {
        "wrong password".to_string()
    } else {
        text.to_string()
    }
}

impl WalletRegistry {
    pub fn new(app: Arc<RwLock<App>>, default_network: String) -> Arc<Self> {
        Self::with_folder(app, default_network, storage_dir())
    }

    pub fn with_folder(
        app: Arc<RwLock<App>>,
        default_network: String,
        folder: PathBuf,
    ) -> Arc<Self> {
        Arc::new(Self {
            app,
            folder,
            open: Default::default(),
            target: Default::default(),
            default_network: StdMutex::new(default_network),
            request_seq: Default::default(),
            send_locks: Default::default(),
            index: Default::default(),
        })
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The address index the privacy check reads, while one is open.
    pub fn set_index(&self, store: Option<&Arc<IndexStore>>) {
        *self.index.lock().unwrap() = store.map(Arc::downgrade);
    }

    pub fn next_request(&self) -> u64 {
        self.request_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }

    /// Whether `handle` is still the open wallet of `file`.
    fn is_current(&self, file: &str, handle: &Arc<Handle>) -> bool {
        self.open
            .lock()
            .unwrap()
            .get(file)
            .is_some_and(|h| Arc::ptr_eq(h, handle))
    }

    fn handle(&self, file: &str) -> Result<Arc<Handle>> {
        self.open
            .lock()
            .unwrap()
            .get(file)
            .cloned()
            .ok_or_else(|| anyhow!("the wallet `{file}` isn't open"))
    }

    pub fn is_open(&self, file: &str) -> bool {
        self.open.lock().unwrap().contains_key(file)
    }

    pub fn open_files(&self) -> Vec<String> {
        self.open.lock().unwrap().keys().cloned().collect()
    }

    fn network(&self) -> Result<NetworkId> {
        let name = match &*self.target.lock().unwrap() {
            Some(t) => t.network.clone(),
            None => self.default_network.lock().unwrap().clone(),
        };
        NetworkId::from_str(&name).map_err(|e| anyhow!("network `{name}`: {e}"))
    }

    // ---- the wallet files ----

    /// The wallet files in the folder (`*.wallet`), with their titles.
    pub async fn list(&self) -> Result<Vec<WalletFile>> {
        check_storage()?;
        let wallet =
            Wallet::try_with_rpc(None, Wallet::local_store().map_err(err)?, None).map_err(err)?;
        let list = wallet.store().wallet_list().await.map_err(err)?;
        let mut files: Vec<WalletFile> = list
            .into_iter()
            .map(|d| WalletFile {
                file: d.filename.trim_end_matches(".wallet").to_string(),
                // The title is in the file's plain header, unauthenticated.
                title: d.title.map(|t| crate::format::clean_text(&t, 64)),
            })
            .collect();
        files.sort_by(|a, b| {
            a.display_name()
                .to_lowercase()
                .cmp(&b.display_name().to_lowercase())
        });
        Ok(files)
    }

    pub async fn refresh_files(&self) {
        let result = self.list().await;
        let mut app = self.app.write().await;
        match result {
            Ok(files) => {
                app.wallets.files = files;
                app.wallets.storage_error = None;
            }
            Err(e) => {
                tracing::warn!("couldn't list the wallets: {e:#}");
                app.wallets.storage_error = Some(format!("{e:#}"));
            }
        }
        app.mark_dirty();
    }

    fn lock_file(&self, file: &str) -> Result<std::fs::File> {
        match self.try_lock_file(file)? {
            Some(lock) => Ok(lock),
            None => bail!("the wallet `{file}` is open in another x4kas process"),
        }
    }

    /// The lock of a wallet's name, or `None` while another process holds it. Any other
    /// failure (the folder can't be written, the disk is full) is an error.
    fn try_lock_file(&self, file: &str) -> Result<Option<std::fs::File>> {
        std::fs::create_dir_all(&self.folder)?;
        let path = self.folder.join(format!("{file}.wallet.lock"));
        let lock = crate::config::open_lock_file(&path)
            .with_context(|| format!("open {}", path.display()))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(lock)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(anyhow!(e).context(format!("lock {}", path.display())))
            }
        }
    }

    /// Copy the wallet file to `<file>.wallet.bak` once it reads whole. The SDK rewrites
    /// the file in place (truncate, then write, no temporary file): a crash or a full disk
    /// in between would leave a key's only encrypted copy cut short. Called after an open
    /// and after every change to the file's keys or accounts; a copy that doesn't parse
    /// as a whole wallet file (caught mid-write) never replaces the last good one.
    fn backup_wallet_file(&self, file: &str) {
        let from = self.folder.join(format!("{file}.wallet"));
        let to = self.folder.join(format!("{file}.wallet.bak"));
        let backed_up = std::fs::read(&from)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| {
                if !reads_as_wallet_file(&bytes) {
                    bail!("the file doesn't read whole");
                }
                crate::config::replace_file(
                    &to,
                    &self.folder.join(format!("{file}.wallet.bak.tmp")),
                    &bytes,
                )
            });
        if let Err(e) = backed_up {
            tracing::warn!(file, "couldn't back up the wallet file: {e:#}");
        }
    }

    /// An open's error, pointing to the backup copy when the file no longer reads as a
    /// wallet file (cut short or overwritten since the copy was taken) or is gone.
    fn with_backup_hint(&self, file: &str, e: anyhow::Error) -> anyhow::Error {
        let path = self.folder.join(format!("{file}.wallet"));
        let bak = self.folder.join(format!("{file}.wallet.bak"));
        match (std::fs::read(&path), std::fs::read(&bak)) {
            // Only for a file that no longer reads as a wallet file: one that merely
            // differs from the copy is a wallet used since (every new address rewrites
            // it), and copying the older one over it would roll its addresses back.
            (Ok(now), Ok(_)) if !reads_as_wallet_file(&now) => anyhow!(
                "{e:#}. The wallet file is damaged; a copy of it from its last good open is \
                 at {}: close x4kas and copy it over {} to use it",
                bak.display(),
                path.display()
            ),
            (Err(_), Ok(_)) => anyhow!(
                "{e:#}. A copy of the file from its last good open is at {}",
                bak.display()
            ),
            _ => e,
        }
    }

    fn new_wallet(&self, network: NetworkId) -> Result<Arc<Wallet>> {
        check_storage()?;
        let store = Wallet::local_store().map_err(err)?;
        Ok(Wallet::try_with_rpc(None, store, Some(network))
            .map_err(err)?
            .to_arc())
    }

    /// Create a wallet file with a key from `args.mnemonic` and its HD accounts, and leave
    /// it open.
    pub async fn create(self: &Arc<Self>, args: CreateWallet) -> Result<String> {
        check_new_password(&args.wallet_secret)?;
        let network = self.network()?;
        let base = file_name_for(&args.title);
        let existing: HashSet<String> = self.list().await?.into_iter().map(|f| f.file).collect();
        // A name no file has, checked again once its lock is held: another process
        // (the CLI, say) may have created one since the list was read, and a file found
        // here must never be touched by the clean-up below.
        let mut n = 2;
        let mut file = base.clone();
        let lock = loop {
            if !existing.contains(&file) {
                let lock = self.lock_file(&file)?;
                if !self.folder.join(format!("{file}.wallet")).exists() {
                    break lock;
                }
            }
            file = format!("{base}-{n}");
            n += 1;
        };
        let wallet = self.new_wallet(network)?;
        let mnemonic = Secret::from(normalize_phrase(args.mnemonic.as_str().map_err(err)?));
        Mnemonic::new(mnemonic.as_str().map_err(err)?, Language::English)
            .map_err(|e| anyhow!("not a valid mnemonic: {e}"))?;
        let mut written = false;
        match self
            .create_inner(&file, &wallet, &args, mnemonic, &mut written)
            .await
        {
            Ok(()) => {}
            Err(e) => {
                // A file without its key or accounts mustn't pass for a wallet: set it
                // aside (never deleted: it may hold a key). Only the file this call
                // wrote: nothing else is ever moved or deleted.
                let _ = wallet.close().await;
                let from = self.folder.join(format!("{file}.wallet"));
                if written && from.exists() {
                    let to = self.folder.join(format!(
                        "{file}.wallet.incomplete-{}",
                        crate::format::now_ms()
                    ));
                    if let Err(r) = std::fs::rename(&from, &to) {
                        tracing::warn!(file, "setting an incomplete wallet aside: {r}");
                    }
                    let _ = std::fs::remove_file(WalletMeta::path(&self.folder, &file));
                }
                return Err(e);
            }
        }
        tracing::info!(file, accounts = args.accounts.max(1), "wallet created");
        self.backup_wallet_file(&file);
        let seal = seal_key(&args.wallet_secret)?;
        self.register(&file, wallet, lock, network, seal).await?;
        self.refresh_files().await;
        Ok(file)
    }

    async fn create_inner(
        &self,
        file: &str,
        wallet: &Arc<Wallet>,
        args: &CreateWallet,
        mnemonic: Secret,
        written: &mut bool,
    ) -> Result<()> {
        let create = WalletCreateArgs::new(
            Some(args.title.clone()),
            Some(file.to_string()),
            EncryptionKind::XChaCha20Poly1305,
            None,
            false,
        );
        wallet
            .create_wallet(&args.wallet_secret, create)
            .await
            .map_err(err)?;
        *written = true;
        let key = PrvKeyDataCreateArgs::new(
            Some("Key 1".into()),
            args.passphrase.clone(),
            mnemonic,
            PrvKeyDataVariantKind::Mnemonic,
        );
        let key_id = wallet
            .create_prv_key_data(&args.wallet_secret, key)
            .await
            .map_err(err)?;
        if args.backed_up {
            self.mark_backed_up(file, &key_id.to_string()).await?;
        }
        {
            let guard = wallet.guard();
            let guard = guard.lock().await;
            for index in 0..args.accounts.max(1) {
                let account_args = AccountCreateArgs::Bip32 {
                    prv_key_data_args: PrvKeyDataArgs::new(key_id, args.passphrase.clone()),
                    account_args: AccountCreateArgsBip32::new(None, Some(index as u64)),
                };
                wallet
                    .create_account(&args.wallet_secret, account_args, true, &guard)
                    .await
                    .map_err(err)?;
            }
        }
        Ok(())
    }

    /// Copy a wallet file from elsewhere (kaspa-ng's or kaspa-cli's `~/.kaspa`) into the
    /// wallets folder; it opens with its own password.
    pub async fn import_file(&self, source: &Path) -> Result<String> {
        let name = source
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow!("{} isn't a wallet file", source.display()))?;
        if source.extension().and_then(|e| e.to_str()) != Some("wallet") {
            bail!("{} isn't a .wallet file", source.display());
        }
        std::fs::create_dir_all(&self.folder)?;
        let mut source_file =
            std::fs::File::open(source).with_context(|| format!("open {}", source.display()))?;
        let mut n = 1;
        let (file, mut target) = loop {
            let file = match n {
                1 => file_name_for(name),
                _ => format!("{}-{n}", file_name_for(name)),
            };
            n += 1;
            // Under the name's lock, and only into a file that didn't exist: an import or
            // create of the same name in another process never gets overwritten. Created
            // afresh, so it takes the folder's private mode, not the source's.
            // Only a name another process holds is skipped: any other failure would
            // repeat for every name, without end.
            let Some(lock) = self.try_lock_file(&file)? else {
                continue;
            };
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.folder.join(format!("{file}.wallet")))
            {
                Ok(target) => break (file, (target, lock)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let copied =
            std::io::copy(&mut source_file, &mut target.0).and_then(|_| target.0.sync_all());
        if let Err(e) = copied {
            drop(target);
            let _ = std::fs::remove_file(self.folder.join(format!("{file}.wallet")));
            return Err(anyhow!("copy {}: {e}", source.display()));
        }
        drop(target);
        tracing::info!(file, "wallet file imported");
        self.refresh_files().await;
        Ok(file)
    }

    /// Open a wallet file with its password and activate its accounts.
    pub async fn open(self: &Arc<Self>, file: &str, secret: Secret) -> Result<()> {
        if self.is_open(file) {
            return Ok(());
        }
        let network = self.network()?;
        let lock = self.lock_file(file)?;
        let wallet = self.new_wallet(network)?;
        {
            let guard = wallet.guard();
            let guard = guard.lock().await;
            if let Err(e) = wallet
                .open(&secret, Some(file.to_string()), Default::default(), &guard)
                .await
            {
                return Err(self.with_backup_hint(file, anyhow!("{e}")));
            }
        }
        if let Err(e) = check_address_indexes(&wallet).await {
            let _ = wallet.close().await;
            return Err(e);
        }
        tracing::info!(file, "wallet opened");
        self.backup_wallet_file(file);
        let seal = seal_key(&secret)?;
        self.register(file, wallet, lock, network, seal).await
    }

    /// Track an open wallet: start it, connect it and follow its events.
    async fn register(
        self: &Arc<Self>,
        file: &str,
        wallet: Arc<Wallet>,
        lock: std::fs::File,
        network: NetworkId,
        seal: Secret,
    ) -> Result<()> {
        let handle = Arc::new(Handle {
            wallet: wallet.clone(),
            client: StdMutex::new(None),
            _lock: lock,
            events: StdMutex::new(None),
            network,
            started: Default::default(),
            facts: Default::default(),
            binding: Default::default(),
            unseen_frozen: Default::default(),
            seal: StdMutex::new(seal),
        });
        // Listen before anything starts, so no event is missed.
        let events = wallet.multiplexer().channel();
        self.open
            .lock()
            .unwrap()
            .insert(file.to_string(), handle.clone());
        let this = self.clone();
        let name = file.to_string();
        let task = tokio::spawn(async move {
            this.follow_events(name, events).await;
        });
        *handle.events.lock().unwrap() = Some(task);
        let target = self.target.lock().unwrap().clone();
        self.bind(&handle, target.as_ref()).await;
        let activated = {
            let guard = wallet.guard();
            let guard = guard.lock().await;
            wallet.activate_accounts(None, &guard).await.map_err(err)
        };
        if let Err(e) = activated {
            // Never leave a wallet decrypted and running that the user was told didn't
            // open.
            if let Err(close) = self.close(file).await {
                tracing::warn!(file, "closing a wallet that failed to open: {close:#}");
            }
            return Err(e);
        }
        self.app.write().await.wallets.selected = Some(file.to_string());
        self.refresh(file).await;
        Ok(())
    }

    /// The addresses this wallet paid, by its sealed record (never by the SDK's
    /// unauthenticated transaction files).
    fn paid_addresses(&self, file: &str, handle: &Handle) -> HashSet<String> {
        match WalletMeta::load(&WalletMeta::path(&self.folder, file)) {
            Ok(m) => m.paid(&handle.seal.lock().unwrap()),
            Err(e) => {
                tracing::warn!(file, "wallet meta file: {e:#}");
                HashSet::new()
            }
        }
    }

    /// Remember that the wallet paid `addresses`, sealed.
    async fn remember_paid(&self, file: &str, handle: &Handle, addresses: Vec<String>) {
        if addresses.is_empty() {
            return;
        }
        let path = WalletMeta::path(&self.folder, file);
        let seal = handle.seal.lock().unwrap().clone();
        let saved = tokio::task::spawn_blocking(move || {
            WalletMeta::update_file(&path, |m| {
                m.add_paid(&seal, addresses.iter().map(String::as_str));
            })
        })
        .await;
        match saved {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!(file, "recording paid addresses: {e:#}"),
            Err(e) => tracing::warn!(file, "recording paid addresses: {e}"),
        }
    }

    /// Point a wallet at the node (or at none) and start it.
    async fn bind(&self, handle: &Handle, target: Option<&RemoteTarget>) {
        let _binding = handle.binding.lock().await;
        let wallet = &handle.wallet;
        handle.stop().await;
        let old = handle.client.lock().unwrap().take();
        if let Some(old) = old {
            let _ = old.disconnect().await;
        }
        let rpc = match target {
            Some(t) if NetworkId::from_str(&t.network).ok() == Some(handle.network) => {
                match KaspaRpcClient::new_with_args(
                    WrpcEncoding::Borsh,
                    t.url.as_deref(),
                    t.url.is_none().then(Resolver::default),
                    Some(handle.network),
                    None,
                ) {
                    Ok(client) => {
                        let client = Arc::new(client);
                        *handle.client.lock().unwrap() = Some(client.clone());
                        let ctl = client.ctl().clone();
                        let api: Arc<DynRpcApi> = client;
                        Some(Rpc::new(api, ctl))
                    }
                    Err(e) => {
                        tracing::warn!("wallet RPC client: {e}");
                        None
                    }
                }
            }
            _ => None,
        };
        let connect = rpc.is_some();
        if let Err(e) = wallet.bind_rpc(rpc).await {
            tracing::warn!("wallet bind: {e}");
        }
        // The SDK's UTXO processor can't start without a node.
        if connect {
            match wallet.start().await {
                Ok(()) => handle
                    .started
                    .store(true, std::sync::atomic::Ordering::SeqCst),
                Err(e) => tracing::warn!("wallet start: {e}"),
            }
        }
        if connect {
            let client = handle.client.lock().unwrap().clone();
            if let Some(client) = client {
                let options = ConnectOptions {
                    block_async_connect: false,
                    strategy: ConnectStrategy::Retry,
                    ..Default::default()
                };
                if let Err(e) = client.connect(Some(options)).await {
                    tracing::warn!("wallet connect: {e}");
                }
            }
        }
    }

    /// The node changed (or went away). Wallets of another network are closed: their
    /// accounts derive addresses for the network they were opened on.
    pub async fn set_target(self: &Arc<Self>, target: Option<RemoteTarget>) {
        if let Some(t) = &target {
            *self.default_network.lock().unwrap() = t.network.clone();
        }
        *self.target.lock().unwrap() = target.clone();
        let handles: Vec<(String, Arc<Handle>)> = self
            .open
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (file, handle) in handles {
            let other_network = target
                .as_ref()
                .is_some_and(|t| NetworkId::from_str(&t.network).ok() != Some(handle.network));
            if other_network {
                tracing::info!(file, "closing a wallet of another network");
                let _ = self.close(&file).await;
                let mut app = self.app.write().await;
                app.wallets.push_notice(WalletNotice::new(
                    NoticeLevel::Done,
                    format!("Closed wallet `{file}` due to network switch."),
                ));
                app.mark_dirty();
                continue;
            }
            // A send in flight finishes on the node it started with.
            let _sends = self.quiesce(&file).await;
            self.bind(&handle, target.as_ref()).await;
            self.set_sync(
                &file,
                if target.is_some() {
                    SyncView::Connecting
                } else {
                    SyncView::Offline
                },
            )
            .await;
        }
    }

    /// Every send lock of a wallet's accounts, held: no send of it runs until they drop.
    async fn quiesce(&self, file: &str) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
        let prefix = format!("{file}/");
        let locks: Vec<_> = self
            .send_locks
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(_, l)| l.clone())
            .collect();
        let mut guards = Vec::new();
        for l in locks {
            guards.push(l.lock_owned().await);
        }
        guards
    }

    /// Close an open wallet, once any send of it in flight has finished submitting (auto-
    /// lock, a network switch and shutdown never cut a batch in half).
    pub async fn close(&self, file: &str) -> Result<()> {
        let _sends = self.quiesce(file).await;
        let handle = self.open.lock().unwrap().remove(file);
        let Some(handle) = handle else {
            // Nothing open under the name: no view of it may stay either.
            let mut app = self.app.write().await;
            if app.wallets.open.contains_key(file) {
                app.wallets.forget(file);
                app.mark_dirty();
            }
            return Ok(());
        };
        let _binding = handle.binding.lock().await;
        let result = handle.wallet.close().await.map_err(err);
        handle.stop().await;
        let client = handle.client.lock().unwrap().take();
        if let Some(client) = client {
            let _ = client.disconnect().await;
        }
        if let Some(task) = handle.events.lock().unwrap().take() {
            task.abort();
        }
        tracing::info!(file, "wallet closed");
        {
            let mut app = self.app.write().await;
            app.wallets.forget(file);
            app.mark_dirty();
        }
        self.publish_labels().await;
        result
    }

    pub async fn close_all(&self) {
        for file in self.open_files() {
            if let Err(e) = self.close(&file).await {
                tracing::warn!(file, "closing the wallet: {e:#}");
            }
        }
    }

    pub async fn rename_wallet(&self, file: &str, title: &str, secret: Secret) -> Result<()> {
        let handle = self.handle(file)?;
        handle
            .wallet
            .clone()
            .as_api()
            .wallet_rename(Some(title), None, secret)
            .await
            .map_err(err)?;
        drop(handle);
        self.refresh_files().await;
        self.refresh(file).await;
        self.backup_wallet_file(file);
        Ok(())
    }

    pub async fn change_secret(&self, file: &str, old: Secret, new: Secret) -> Result<()> {
        check_new_password(&new)?;
        let handle = self.handle(file)?;
        let (old_seal, new_seal) = (seal_key(&old)?, seal_key(&new)?);
        handle
            .wallet
            .clone()
            .as_api()
            .wallet_change_secret(old, new)
            .await
            .map_err(err)?;
        tracing::info!(file, "wallet password changed");
        // The paid addresses' seals follow the password.
        *handle.seal.lock().unwrap() = new_seal.clone();
        let path = WalletMeta::path(&self.folder, file);
        let resealed = tokio::task::spawn_blocking(move || {
            WalletMeta::update_file(&path, |m| m.reseal(&old_seal, &new_seal))
        })
        .await;
        match resealed {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!(file, "resealing paid addresses: {e:#}"),
            Err(e) => tracing::warn!(file, "resealing paid addresses: {e}"),
        }
        self.backup_wallet_file(file);
        Ok(())
    }

    /// Move a closed wallet's file (and its backup, coin and meta files and transaction
    /// records) into `trash/` beside it.
    pub async fn delete(&self, file: &str) -> Result<()> {
        if self.is_open(file) {
            bail!("close the wallet first");
        }
        let _lock = self.lock_file(file)?;
        let trash = self.folder.join("trash");
        std::fs::create_dir_all(&trash)?;
        let stamp = crate::format::now_ms();
        for name in [
            format!("{file}.wallet"),
            format!("{file}.wallet.bak"),
            format!("{file}.coins.toml"),
            format!("{file}.meta.toml"),
            // The SDK's transaction records, one file per transaction, unencrypted.
            format!("{file}.transactions"),
        ] {
            let from = self.folder.join(&name);
            if from.exists() {
                std::fs::rename(&from, trash.join(format!("{name}.{stamp}")))?;
            }
        }
        let _ = std::fs::remove_file(self.folder.join(format!("{file}.wallet.lock")));
        tracing::info!(file, "wallet moved to the trash");
        self.refresh_files().await;
        Ok(())
    }

    // ---- backups ----

    /// A key's recovery secret (its words, for a mnemonic), decrypted with the wallet's
    /// password and, when the key has one, its BIP39 passphrase.
    pub async fn recovery_secret(
        &self,
        file: &str,
        key_id: &str,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
        request: u64,
    ) -> Result<RevealedSecret> {
        let handle = self.handle(file)?;
        let (data, payment) =
            load_key_data(&handle.wallet, key_id, &wallet_secret, payment_secret).await?;
        let variant = data
            .as_variant(payment.as_ref())
            .map_err(|e| anyhow!("{e}"))?;
        let (kind, text) = match &*variant {
            PrvKeyDataVariant::Mnemonic(t) => ("mnemonic", t.clone()),
            PrvKeyDataVariant::Bip39Seed(t) => ("BIP39 seed", t.clone()),
            PrvKeyDataVariant::ExtendedPrivateKey(t) => ("extended private key", t.clone()),
            PrvKeyDataVariant::SecretKey(t) => ("private key", t.clone()),
        };
        tracing::info!(file, "recovery secret shown");
        Ok(RevealedSecret {
            request,
            key_id: key_id.to_string(),
            kind,
            text,
        })
    }

    /// Record that a key's recovery secret was written down.
    pub async fn mark_backed_up(&self, file: &str, key_id: &str) -> Result<()> {
        let path = WalletMeta::path(&self.folder, file);
        let key = key_id.to_string();
        tokio::task::spawn_blocking(move || {
            WalletMeta::update_file(&path, |m| {
                m.backed_up.insert(key, crate::format::now_ms());
            })
        })
        .await??;
        tracing::info!(file, "key marked backed up");
        self.refresh(file).await;
        Ok(())
    }

    // ---- keys and accounts ----

    /// Add a key (a mnemonic) to a wallet and create its first HD account.
    pub async fn add_key(
        &self,
        file: &str,
        wallet_secret: Secret,
        mnemonic: Secret,
        passphrase: Option<Secret>,
        name: Option<String>,
        accounts: u32,
    ) -> Result<()> {
        let handle = self.handle(file)?;
        let wallet = &handle.wallet;
        let phrase = Secret::from(normalize_phrase(mnemonic.as_str().map_err(err)?));
        validate_mnemonic(phrase.as_str().map_err(err)?)?;
        let keys = wallet
            .clone()
            .as_api()
            .prv_key_data_enumerate()
            .await
            .map_err(err)?;
        let name = name.unwrap_or_else(|| format!("Key {}", keys.len() + 1));
        let args = PrvKeyDataCreateArgs::new(
            Some(name),
            passphrase.clone(),
            phrase,
            PrvKeyDataVariantKind::Mnemonic,
        );
        let key_id = wallet
            .create_prv_key_data(&wallet_secret, args)
            .await
            .map_err(err)?;
        // The user typed the words in: they have them.
        self.mark_backed_up(file, &key_id.to_string()).await?;
        let guard = wallet.guard();
        let guard = guard.lock().await;
        let mut ids = Vec::new();
        for index in 0..accounts.max(1) {
            let account_args = AccountCreateArgs::Bip32 {
                prv_key_data_args: PrvKeyDataArgs::new(key_id, passphrase.clone()),
                account_args: AccountCreateArgsBip32::new(None, Some(index as u64)),
            };
            let account = wallet
                .create_account(&wallet_secret, account_args, true, &guard)
                .await
                .map_err(err)?;
            ids.push(*account.id());
        }
        wallet
            .activate_accounts(Some(&ids), &guard)
            .await
            .map_err(err)?;
        drop(guard);
        tracing::info!(file, "key added");
        self.refresh(file).await;
        self.backup_wallet_file(file);
        Ok(())
    }

    /// Create an HD account on one of the wallet's keys, at the index after the key's
    /// highest, so the accounts never leave a gap other wallets' recovery stops at.
    pub async fn create_account(
        &self,
        file: &str,
        wallet_secret: Secret,
        key_id: &str,
        passphrase: Option<Secret>,
        name: Option<String>,
    ) -> Result<String> {
        let handle = self.handle(file)?;
        let wallet = &handle.wallet;
        let key = key_by_id(wallet, key_id).await?;
        let index = account_indexes(wallet, &key)
            .iter()
            .max()
            .map_or(0, |m| m + 1);
        let ids =
            create_accounts_at(wallet, &wallet_secret, key, passphrase, &[(index, name)]).await?;
        tracing::info!(file, index, "account created");
        self.refresh(file).await;
        self.backup_wallet_file(file);
        Ok(ids[0].to_string())
    }

    /// Look for a key's used BIP44 accounts, as a discovery does for a mnemonic (on a
    /// connection of its own), and create every account up to the last used one the
    /// wallet lacks: an account another wallet made past a gap, without a typed index.
    pub async fn find_accounts(
        &self,
        file: &str,
        wallet_secret: Secret,
        key_id: &str,
        passphrase: Option<Secret>,
        address_extent: u32,
        account_extent: u32,
    ) -> Result<FoundAccounts> {
        let handle = self.handle(file)?;
        let wallet = &handle.wallet;
        let (data, passphrase) = load_key_data(wallet, key_id, &wallet_secret, passphrase).await?;
        let (client, scanner) = self.scan_wallet().await?;
        let result = self
            .scan_accounts(
                &scanner,
                &data,
                passphrase.clone(),
                address_extent,
                account_extent,
            )
            .await;
        let _ = client.disconnect().await;
        let discovery = result?;
        let have = account_indexes(wallet, &data.id);
        let missing: Vec<(u64, Option<String>)> = discovery
            .last_used
            .map_or(0..0, |last| 0..u64::from(last) + 1)
            .filter(|i| !have.contains(i))
            .map(|i| (i, None))
            .collect();
        if !missing.is_empty() {
            create_accounts_at(wallet, &wallet_secret, data.id, passphrase, &missing).await?;
            self.refresh(file).await;
            self.backup_wallet_file(file);
        }
        let created: Vec<u64> = missing.into_iter().map(|(i, _)| i).collect();
        tracing::info!(file, created = created.len(), "accounts found");
        Ok(FoundAccounts { discovery, created })
    }

    /// Add a watch-only HD account from an extended public key (kpub/xpub).
    pub async fn import_xpub(
        &self,
        file: &str,
        wallet_secret: Secret,
        name: Option<String>,
        xpub: String,
    ) -> Result<()> {
        let handle = self.handle(file)?;
        let wallet = &handle.wallet;
        let guard = wallet.guard();
        let guard = guard.lock().await;
        let args = AccountCreateArgs::Bip32Watch {
            account_args: AccountCreateArgsBip32Watch::new(
                name.filter(|n| !n.trim().is_empty()),
                vec![xpub.trim().to_string()],
            ),
        };
        let account = wallet
            .create_account(&wallet_secret, args, true, &guard)
            .await
            .map_err(err)?;
        let id = *account.id();
        wallet
            .activate_accounts(Some(&[id]), &guard)
            .await
            .map_err(err)?;
        drop(guard);
        tracing::info!(file, "watch-only account imported");
        self.refresh(file).await;
        self.backup_wallet_file(file);
        Ok(())
    }

    pub async fn rename_account(
        &self,
        file: &str,
        account: &str,
        name: Option<String>,
        secret: Secret,
    ) -> Result<()> {
        let (_, acc) = self.account(file, account)?;
        acc.rename(&secret, name.as_deref().filter(|n| !n.trim().is_empty()))
            .await
            .map_err(err)?;
        self.refresh(file).await;
        self.backup_wallet_file(file);
        Ok(())
    }

    fn account(&self, file: &str, account: &str) -> Result<(Arc<Handle>, Arc<dyn Account>)> {
        let handle = self.handle(file)?;
        let acc = handle
            .wallet
            .active_accounts()
            .collect()
            .into_iter()
            .find(|a| a.id().to_string() == account)
            .ok_or_else(|| anyhow!("no such account in this wallet"))?;
        Ok((handle, acc))
    }

    /// Derive the next receive or change address.
    pub async fn new_address(&self, file: &str, account: &str, chain: Chain) -> Result<String> {
        let (_, acc) = self.account(file, account)?;
        let d = acc
            .as_derivation_capable()
            .map_err(|_| anyhow!("this account has a single address"))?;
        let address = match chain {
            Chain::Receive => d.new_receive_address().await,
            Chain::Change => d.new_change_address().await,
        }
        .map_err(err)?;
        self.refresh(file).await;
        Ok(address.to_string())
    }

    /// Scan the account's addresses for funds: past its last used address by the gap
    /// window, or (`depth`) up to a derivation index on both chains.
    pub async fn rescan(
        &self,
        file: &str,
        account: &str,
        window: Option<usize>,
        depth: Option<u32>,
    ) -> Result<()> {
        let (_, acc) = self.account(file, account)?;
        while_busy(
            &self.app,
            file,
            "Scanning addresses…",
            acc.clone().scan(window, depth),
        )
        .await
        .map_err(err)?;
        tracing::info!(file, depth, "account rescanned");
        self.refresh(file).await;
        Ok(())
    }

    /// Find the BIP44 accounts of a mnemonic that hold funds, on a connection of its own.
    /// Returns the last account index with funds (0 when none has).
    pub async fn discover(
        &self,
        mnemonic: Secret,
        passphrase: Option<Secret>,
        address_extent: u32,
        account_extent: u32,
    ) -> Result<Discovery> {
        use kaspa_wallet_core::storage::PrvKeyData;

        let phrase = normalize_phrase(mnemonic.as_str().map_err(err)?);
        let mnemonic = Mnemonic::new(&phrase, Language::English)
            .map_err(|e| anyhow!("not a valid mnemonic: {e}"))?;
        let key = PrvKeyData::try_new_from_mnemonic(
            mnemonic,
            passphrase.as_ref(),
            EncryptionKind::XChaCha20Poly1305,
        )
        .map_err(err)?;
        let (client, wallet) = self.scan_wallet().await?;
        let result = self
            .scan_accounts(&wallet, &key, passphrase, address_extent, account_extent)
            .await;
        let _ = client.disconnect().await;
        result
    }

    /// A connection to the current target and a wallet in memory over it, for scanning
    /// accounts without the open wallets' clients (the caller disconnects it).
    async fn scan_wallet(&self) -> Result<(Arc<KaspaRpcClient>, Arc<Wallet>)> {
        let target = self
            .target
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("connect to a node to look for accounts"))?;
        let network = NetworkId::from_str(&target.network).map_err(err)?;
        let client = Arc::new(
            KaspaRpcClient::new_with_args(
                WrpcEncoding::Borsh,
                target.url.as_deref(),
                target.url.is_none().then(Resolver::default),
                Some(network),
                None,
            )
            .map_err(err)?,
        );
        client
            .connect(Some(ConnectOptions {
                block_async_connect: true,
                strategy: ConnectStrategy::Fallback,
                connect_timeout: Some(CONNECT_TIMEOUT),
                ..Default::default()
            }))
            .await
            .map_err(err)?;
        let ctl = client.ctl().clone();
        let api: Arc<DynRpcApi> = client.clone();
        let wallet = Wallet::try_with_rpc(
            Some(Rpc::new(api, ctl)),
            Wallet::resident_store().map_err(err)?,
            Some(network),
        )
        .map_err(err)?
        .to_arc();
        Ok((client, wallet))
    }

    /// The SDK's `scan_bip44_accounts`, which counts an account used only by the UTXOs
    /// its addresses hold now, made to count what the address index saw too (an account
    /// emptied since still holds history, and the accounts after it may hold funds).
    async fn scan_accounts(
        &self,
        wallet: &Arc<Wallet>,
        key: &kaspa_wallet_core::storage::PrvKeyData,
        passphrase: Option<Secret>,
        address_extent: u32,
        account_extent: u32,
    ) -> Result<Discovery> {
        use kaspa_wallet_core::account::{BIP32_ACCOUNT_KIND, bip32::Bip32};

        let store = self
            .index
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade());
        let mut last_used = None;
        let mut index = 0u32;
        while index < last_used.map_or(0, |l| l + 1) + account_extent {
            let xpub = key
                .create_xpub(passphrase.as_ref(), BIP32_ACCOUNT_KIND.into(), index as u64)
                .await
                .map_err(err)?;
            let addresses = Bip32::try_new(
                wallet,
                None,
                key.id,
                index as u64,
                Arc::new(vec![xpub]),
                false,
            )
            .await
            .map_err(err)?
            .get_address_range_for_scan(0..address_extent)
            .map_err(err)?;
            let mut used = !wallet
                .rpc_api()
                .get_utxos_by_addresses(addresses.clone())
                .await
                .map_err(err)?
                .is_empty();
            if !used && let Some(store) = store.clone() {
                let names: Vec<String> = addresses.iter().map(|a| a.to_string()).collect();
                used = tokio::task::spawn_blocking(move || {
                    names
                        .iter()
                        .any(|a| store.lookup(a).ok().flatten().is_some())
                })
                .await
                .unwrap_or(false);
            }
            if used {
                last_used = Some(index);
            }
            index += 1;
        }
        Ok(Discovery {
            last_used,
            accounts_searched: index,
            addresses_per_chain: address_extent,
            history_checked: store.is_some(),
        })
    }

    // ---- coin control ----

    pub async fn set_frozen(
        &self,
        file: &str,
        account: &str,
        outpoints: Vec<Outpoint>,
        frozen: bool,
    ) -> Result<()> {
        let path = CoinFile::path(&self.folder, file);
        let account = account.to_string();
        tokio::task::spawn_blocking(move || {
            CoinFile::update_file(&path, |f| f.set_frozen(&account, &outpoints, frozen))
        })
        .await??;
        self.refresh(file).await;
        Ok(())
    }

    /// An account's frozen UTXOs. A coin file that doesn't load is an error, never an
    /// empty set: sending then would spend what the user froze.
    fn frozen(&self, file: &str, account: &str) -> Result<BTreeSet<Outpoint>> {
        CoinFile::load(&CoinFile::path(&self.folder, file))
            .and_then(|f| f.frozen(account))
            .map_err(|e| {
                tracing::warn!(file, "coin file: {e:#}");
                anyhow!(
                    "the frozen UTXOs ({}) can't be read, so nothing is sent: {e:#}",
                    CoinFile::path(&self.folder, file).display()
                )
            })
    }

    // ---- sending ----

    /// The node's fee rate estimate (sompi per gram), low / normal / priority.
    pub async fn fee_rates(&self) -> Result<FeeRates> {
        let handle = self
            .open
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .ok_or_else(|| anyhow!("no open wallet"))?;
        let api = handle
            .wallet
            .try_rpc_api()
            .ok_or_else(|| anyhow!("not connected"))?;
        let estimate = api.get_fee_estimate().await.map_err(err)?;
        let priority = &estimate.priority_bucket;
        // A level the node gave no bucket for falls back to the next cheaper rate, but
        // never to another bucket's inclusion time: that would promise the fastest
        // inclusion for the cheapest fee.
        let (low, low_seconds) = estimate
            .low_buckets
            .first()
            .map(|b| (b.feerate, Some(b.estimated_seconds)))
            .unwrap_or((1.0, None));
        let (normal, normal_seconds) = estimate
            .normal_buckets
            .first()
            .map(|b| (b.feerate, Some(b.estimated_seconds)))
            .unwrap_or((low, None));
        Ok(FeeRates {
            low,
            normal,
            priority: priority.feerate,
            low_seconds,
            normal_seconds,
            priority_seconds: Some(priority.estimated_seconds),
        })
    }

    /// The inputs a draft may use, mature only: (the iterator's entries, the priority ones).
    fn inputs(
        &self,
        file: &str,
        acc: &Arc<dyn Account>,
        coins: &CoinControl,
        busy: &BTreeSet<Outpoint>,
    ) -> Result<(
        Vec<UtxoEntryReference>,
        Option<Vec<UtxoEntryReference>>,
        u64,
    )> {
        // Never what a transaction in the mempool already spends (the SDK forgets its
        // own outgoing transactions on a rescan or reconnect, and a replacement is
        // submitted around it).
        let mature: Vec<_> = mature_entries(acc)
            .into_iter()
            .filter(|u| !busy.contains(&outpoint_of(u)))
            .collect();
        let frozen = self.frozen(file, &acc.id().to_string())?;
        let key = |u: &UtxoEntryReference| outpoint_of(u);
        let selected: BTreeSet<Outpoint> = coins.selected().iter().cloned().collect();
        match coins {
            CoinControl::Auto => {
                let free: Vec<_> = mature
                    .into_iter()
                    .filter(|u| !frozen.contains(&key(u)))
                    .collect();
                let total = free.iter().map(|u| u.amount()).sum();
                Ok((free, None, total))
            }
            CoinControl::Exactly(order) => {
                // In the order given: a reviewed send lists its inputs as the generator
                // took them, so it generates the same transactions again.
                let mut by_outpoint: HashMap<Outpoint, UtxoEntryReference> =
                    mature.into_iter().map(|u| (key(&u), u)).collect();
                let chosen: Vec<_> = order.iter().filter_map(|o| by_outpoint.remove(o)).collect();
                if chosen.len() != selected.len() {
                    bail!(
                        "{} of the selected UTXOs aren't spendable now (pending, already spent or unknown)",
                        selected.len() - chosen.len()
                    );
                }
                let total = chosen.iter().map(|u| u.amount()).sum();
                Ok((chosen, None, total))
            }
            CoinControl::Prefer(_) => {
                let (chosen, rest): (Vec<_>, Vec<_>) =
                    mature.into_iter().partition(|u| selected.contains(&key(u)));
                let rest: Vec<_> = rest
                    .into_iter()
                    .filter(|u| !frozen.contains(&key(u)))
                    .collect();
                let total = chosen.iter().chain(rest.iter()).map(|u| u.amount()).sum();
                Ok((rest, Some(chosen), total))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn generator(
        &self,
        handle: &Handle,
        file: &str,
        acc: &Arc<dyn Account>,
        draft: &SendDraft,
        destination: PaymentDestination,
        signer: Option<Arc<Signer>>,
        busy: &BTreeSet<Outpoint>,
    ) -> Result<Built> {
        if let Some(r) = draft.fee_rate
            && (!r.is_finite() || !(1.0..=MAX_FEE_RATE).contains(&r))
        {
            bail!("the fee rate must be between 1 and {MAX_FEE_RATE} sompi/gram");
        }
        let fees = fees_for(&destination, draft.priority_fee)?;
        let (iter, priority, total) = self.inputs(file, acc, &draft.coins, busy)?;
        let change = acc.change_address().map_err(err)?;
        // The generator takes the priority entries first, then the iterator's.
        let order = priority
            .iter()
            .flatten()
            .chain(iter.iter())
            .map(outpoint_of)
            .collect();
        let mut settings = GeneratorSettings::try_new_with_iterator(
            handle.network,
            Box::new(iter.into_iter()),
            priority,
            change.clone(),
            acc.sig_op_count(),
            acc.minimum_signatures(),
            destination,
            draft.fee_rate,
            fees,
            draft.payload.clone(),
            Some(handle.wallet.multiplexer().clone()),
        )
        .map_err(err)?;
        settings.source_utxo_context = Some(acc.utxo_context().clone());
        let signer = signer.map(|s| s as Arc<dyn kaspa_wallet_core::tx::SignerT>);
        Ok(Built {
            generator: Generator::try_new(settings, signer, None).map_err(err)?,
            total,
            order,
            change,
        })
    }

    /// Run a generator to its end without signing or submitting anything.
    async fn run_to_end(built: &Built) -> Result<Generated> {
        let mut stream = built.generator.stream();
        let mut transactions = Vec::new();
        let mut spent = HashSet::new();
        while let Some(tx) = stream.try_next().await.map_err(err)? {
            spent.extend(tx.utxo_entries().values().map(outpoint_of));
            transactions.push(tx);
        }
        // The account's UTXOs only: a batch also spends its own intermediate outputs.
        let inputs = built
            .order
            .iter()
            .filter(|o| spent.contains(*o))
            .cloned()
            .collect();
        // Every output pays the change address but the final transaction's payments.
        let prefix = built.change.prefix;
        let mut payments = Vec::new();
        for (i, tx) in transactions.iter().enumerate() {
            let last = i + 1 == transactions.len();
            for o in &tx.transaction().outputs {
                let address =
                    kaspa_txscript::extract_script_pub_key_address(&o.script_public_key, prefix)
                        .map_err(|_| anyhow!("the generator made a non-standard output"))?;
                if address == built.change {
                    continue;
                }
                if !last {
                    bail!("a compounding transaction pays outside the account");
                }
                payments.push((address.to_string(), o.value));
            }
        }
        Ok(Generated {
            summary: built.generator.summary(),
            transactions,
            inputs,
            payments,
        })
    }

    /// For a "Max" send: what a payment of `amount` leaves over as change, or `None` when
    /// the inputs don't cover it with its fees.
    async fn max_leftover(
        &self,
        handle: &Handle,
        file: &str,
        acc: &Arc<dyn Account>,
        draft: &SendDraft,
        amount: u64,
        busy: &BTreeSet<Outpoint>,
    ) -> Result<Option<u64>> {
        let destination = Self::destination(handle.network, &draft.target, Some(amount))?;
        let built = self.generator(handle, file, acc, draft, destination, None, busy)?;
        match Self::run_to_end(&built).await {
            Ok(run) => {
                Ok(Some(built.total.saturating_sub(
                    amount.saturating_add(run.summary.aggregate_fees),
                )))
            }
            Err(e) => {
                tracing::debug!("max send of {amount} doesn't fit: {e:#}");
                Ok(None)
            }
        }
    }

    /// For a "Max" send: the largest amount the inputs pay with the fees. It starts from
    /// a consolidation's fees (the payment's output may cost more or less mass than a
    /// change output) and searches from there.
    async fn fit_max(
        &self,
        handle: &Handle,
        file: &str,
        acc: &Arc<dyn Account>,
        draft: &SendDraft,
        busy: &BTreeSet<Outpoint>,
    ) -> Result<u64> {
        // A consolidation carries no priority fee: the search adds it back.
        let sweep = SendDraft {
            priority_fee: 0,
            ..draft.clone()
        };
        let consolidation = self.generator(
            handle,
            file,
            acc,
            &sweep,
            PaymentDestination::Change,
            None,
            busy,
        )?;
        let total = consolidation.total;
        let fees = Self::run_to_end(&consolidation)
            .await?
            .summary
            .aggregate_fees;
        let amount = total
            .checked_sub(fees)
            .filter(|a| *a > 0)
            .ok_or_else(|| anyhow!("the inputs don't cover the fees"))?;
        search_max(total, amount, |a| {
            self.max_leftover(handle, file, acc, draft, a, busy)
        })
        .await
    }

    /// The outputs of a send, every address checked against the wallet's network.
    fn destination(
        network: NetworkId,
        target: &SendTarget,
        max: Option<u64>,
    ) -> Result<PaymentDestination> {
        let prefix = Prefix::from(network);
        let parse = |a: &str| -> Result<Address> {
            let address = Address::try_from(a.trim()).map_err(|e| anyhow!("{a}: {e}"))?;
            if address.prefix != prefix {
                bail!(
                    "{a} is a {} address, but the wallet is on {network}",
                    address.prefix
                );
            }
            Ok(address)
        };
        Ok(match target {
            SendTarget::Consolidate => PaymentDestination::Change,
            SendTarget::Max(address) => {
                PaymentOutputs::from((parse(address)?, max.unwrap_or(0))).into()
            }
            SendTarget::Outputs(outputs) => {
                if outputs.is_empty() {
                    bail!("no destination");
                }
                let mut total = 0u64;
                let outputs = outputs
                    .iter()
                    .map(|(a, amount)| {
                        if *amount == 0 {
                            bail!("an output has no amount");
                        }
                        total = total
                            .checked_add(*amount)
                            .filter(|t| *t <= MAX_SOMPI)
                            .ok_or_else(|| anyhow!("the amounts add up to more KAS than exist"))?;
                        Ok(PaymentOutput::new(parse(a)?, *amount))
                    })
                    .collect::<Result<Vec<_>>>()?;
                PaymentOutputs { outputs }.into()
            }
        })
    }

    /// What a generator run does, as a preview.
    fn preview(draft: &SendDraft, max: Option<u64>, total: u64, run: &Generated) -> SendPreview {
        let summary = &run.summary;
        let amount = match &draft.target {
            SendTarget::Outputs(o) => o.iter().fold(0u64, |t, (_, a)| t.saturating_add(*a)),
            SendTarget::Max(_) => max.unwrap_or(0),
            SendTarget::Consolidate => summary.final_transaction_amount.unwrap_or(0),
        };
        SendPreview {
            amount,
            fees: summary.aggregate_fees,
            mass: summary.aggregate_mass,
            transactions: summary.number_of_generated_transactions,
            utxos: summary.aggregated_utxos,
            selected_total: (!matches!(draft.coins, CoinControl::Auto)).then_some(total),
            inputs: run.inputs.clone(),
            payments: run.payments.clone(),
            draft: None,
            warnings: Vec::new(),
            privacy: None,
        }
    }

    /// What a draft would do, without signing.
    pub async fn estimate(&self, file: &str, draft: &SendDraft) -> Result<SendPreview> {
        let (handle, acc) = self.account(file, &draft.account)?;
        let busy = self.mempool_spent(file, &handle, &acc).await;
        let max = match &draft.target {
            SendTarget::Max(_) => Some(self.fit_max(&handle, file, &acc, draft, &busy).await?),
            _ => None,
        };
        let destination = Self::destination(handle.network, &draft.target, max)?;
        let built = self.generator(&handle, file, &acc, draft, destination, None, &busy)?;
        let run = Self::run_to_end(&built).await?;
        let mut preview = Self::preview(draft, max, built.total, &run);
        preview.draft = Some(draft.clone());
        preview.warnings = self
            .send_warnings(file, &handle, &acc, draft, &preview)
            .await;
        preview.privacy = Some(self.privacy_report(file, &handle, &acc, draft, &run).await);
        Ok(preview)
    }

    /// The account's derived addresses (both chains), from its last snapshot.
    async fn account_addresses(&self, file: &str, account: &str) -> Vec<Address> {
        let app = self.app.read().await;
        app.wallets
            .open
            .get(file)
            .and_then(|w| w.account(account))
            .map(|v| {
                v.addresses
                    .iter()
                    .filter_map(|r| Address::try_from(r.address.as_str()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The account's UTXOs that transactions in the node's mempool spend: never inputs
    /// of a new send. Empty without a node (nothing can be sent then anyway).
    async fn mempool_spent(
        &self,
        file: &str,
        handle: &Handle,
        acc: &Arc<dyn Account>,
    ) -> BTreeSet<Outpoint> {
        let Some(api) = handle
            .wallet
            .try_rpc_api()
            .filter(|_| handle.wallet.is_connected())
        else {
            return BTreeSet::new();
        };
        let addresses = self.account_addresses(file, &acc.id().to_string()).await;
        if addresses.is_empty() {
            return BTreeSet::new();
        }
        match api
            .get_mempool_entries_by_addresses(addresses, true, false)
            .await
        {
            Ok(entries) => entries
                .iter()
                .flat_map(|e| &e.sending)
                .flat_map(|e| &e.transaction.inputs)
                .map(|i| Outpoint {
                    txid: i.previous_outpoint.transaction_id.to_string(),
                    index: i.previous_outpoint.index,
                })
                .collect(),
            Err(e) => {
                tracing::debug!("wallet mempool entries: {e}");
                BTreeSet::new()
            }
        }
    }

    /// The lock that makes an account's sends one at a time, so two never pick the same
    /// UTXOs before the first is registered as outgoing.
    fn send_lock(&self, file: &str, account: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.send_locks
            .lock()
            .unwrap()
            .entry(format!("{file}/{account}"))
            .or_default()
            .clone()
    }

    /// Sign and submit the send `reviewed` previews, and nothing else: `draft` must be
    /// the draft it previews, its inputs and payments, and for a "Max" send its amount,
    /// are pinned, and it fails without submitting anything when the transactions
    /// generated differ from the review (the UTXOs or the fee rate changed). Every
    /// transaction is signed before the first is submitted; when one fails to submit,
    /// those before it are out, and come back in [`SendResult::error`]'s company.
    /// Progress goes to `app.wallets.send`.
    pub async fn send(
        self: &Arc<Self>,
        file: &str,
        draft: &SendDraft,
        reviewed: &SendPreview,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    ) -> Result<SendResult> {
        let (handle, acc) = self.account(file, &draft.account)?;
        let sending = self.lock_sends(file, &acc).await;
        handle.connected_rpc()?;
        let pinned = self.check_reviewed(file, &acc, draft, reviewed)?;
        let keydata = acc
            .prv_key_data(wallet_secret)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let signer = Arc::new(Signer::new(acc.clone(), keydata, payment_secret));
        let (run, generated) = self
            .regenerate(&handle, file, &acc, &pinned, reviewed, Some(signer))
            .await?;
        for tx in &run.transactions {
            tx.try_sign().map_err(err)?;
        }
        let api = handle.connected_rpc()?;
        let total = run.transactions.len();
        let result = SendResult {
            txids: Vec::new(),
            fees: generated.fees,
            amount: generated.amount,
            error: None,
        };
        let this = self.clone();
        let file_name = file.to_string();
        let account_id = draft.account.clone();
        let transactions = run.transactions;
        let sent = Self::submit_holding(sending, "send", async move {
            this.submit(&file_name, &account_id, &api, transactions, total, result)
                .await
        })
        .await;
        // Only the batch's final transaction pays the destinations: a batch stopped
        // before it paid nobody, and the addresses stay unknown to the warning.
        if sent
            .as_ref()
            .is_ok_and(|r| !r.txids.is_empty() && r.error.is_none())
        {
            let paid = generated.payments.iter().map(|(a, _)| a.clone()).collect();
            self.remember_paid(file, &handle, paid).await;
        }
        sent
    }

    /// Take the account's send lock (`send_lock`), held until the guard drops.
    async fn lock_sends(&self, file: &str, acc: &Arc<dyn Account>) -> SendGuard {
        self.send_lock(file, &acc.id().to_string())
            .lock_owned()
            .await
    }

    /// Run a submission in a task of its own that holds the send lock: a request
    /// aborted at shutdown never stops a batch halfway, and closing the wallet waits
    /// for it. `what` names it in the error when the task itself fails.
    async fn submit_holding<T: Send + 'static>(
        sending: SendGuard,
        what: &str,
        submission: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        tokio::spawn(async move {
            let _sending = sending;
            submission.await
        })
        .await
        .map_err(|e| anyhow!("the {what} task failed: {e}"))?
    }

    /// The checks every reviewed send passes before it is generated again: `draft` is
    /// the draft `reviewed` previews, it has inputs, and none was frozen since. The
    /// draft with the review's inputs and amount pinned (`pinned`).
    fn check_reviewed(
        &self,
        file: &str,
        acc: &Arc<dyn Account>,
        draft: &SendDraft,
        reviewed: &SendPreview,
    ) -> Result<SendDraft> {
        if reviewed.draft.as_ref() != Some(draft) {
            bail!("the send isn't the one reviewed; review it again");
        }
        if reviewed.inputs.is_empty() {
            bail!("the reviewed send has no inputs; review it again");
        }
        self.check_not_frozen(file, acc, draft, reviewed)?;
        Ok(pinned(draft, reviewed))
    }

    /// Generate a pinned reviewed send again (signed when `signer` is given), refusing
    /// it when the transactions differ from the review (`review_mismatch`).
    async fn regenerate(
        &self,
        handle: &Handle,
        file: &str,
        acc: &Arc<dyn Account>,
        pinned: &SendDraft,
        reviewed: &SendPreview,
        signer: Option<Arc<Signer>>,
    ) -> Result<(Generated, SendPreview)> {
        let destination = Self::destination(handle.network, &pinned.target, None)?;
        let busy = self.mempool_spent(file, handle, acc).await;
        let built = self.generator(handle, file, acc, pinned, destination, signer, &busy)?;
        let run = Self::run_to_end(&built).await?;
        let generated = Self::preview(pinned, None, built.total, &run);
        if let Some(diff) = review_mismatch(reviewed, &generated) {
            bail!("the send changed since the review ({diff}); review it again");
        }
        Ok((run, generated))
    }

    /// Refuse a reviewed send that spends a UTXO frozen since the review (one the user
    /// picked by hand may be frozen: they chose it).
    fn check_not_frozen(
        &self,
        file: &str,
        acc: &Arc<dyn Account>,
        draft: &SendDraft,
        reviewed: &SendPreview,
    ) -> Result<()> {
        let frozen = self.frozen(file, &acc.id().to_string())?;
        let picked: BTreeSet<&Outpoint> = draft.coins.selected().iter().collect();
        if reviewed
            .inputs
            .iter()
            .any(|o| frozen.contains(o) && !picked.contains(o))
        {
            bail!("a UTXO of this send was frozen since the review; review it again");
        }
        Ok(())
    }

    async fn submit(
        &self,
        file: &str,
        account: &str,
        api: &Arc<DynRpcApi>,
        transactions: Vec<PendingTransaction>,
        total: usize,
        mut result: SendResult,
    ) -> Result<SendResult> {
        for (i, tx) in transactions.iter().enumerate() {
            match tx.try_submit(api).await {
                Ok(id) => {
                    tracing::debug!(txid = %id, "wallet transaction submitted");
                    result.txids.push(id.to_string());
                }
                Err(e) if i == 0 => bail!("{e}"),
                Err(e) => {
                    let e = format!(
                        "transaction {} of {total} wasn't accepted: {e}; the {} before it were \
                         (they only move funds within the account)",
                        i + 1,
                        i
                    );
                    tracing::warn!(file, "wallet send stopped: {}", crate::format::redact(&e));
                    tracing::debug!(file, "wallet send stopped: {e}");
                    result.error = Some(e);
                    break;
                }
            }
            let mut app = self.app.write().await;
            app.wallets.send.insert(
                (file.to_string(), account.to_string()),
                SendStatus::Sending {
                    submitted: result.txids.len(),
                },
            );
            app.mark_dirty();
        }
        tracing::info!(
            file,
            transactions = result.txids.len(),
            "wallet send submitted"
        );
        Ok(result)
    }

    /// Wait until an open wallet is synced with its node and every account scanned (for
    /// the CLI, which reads balances and UTXOs once).
    pub async fn wait_ready(&self, file: &str, timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let app = self.app.read().await;
                let wallet = app
                    .wallets
                    .open
                    .get(file)
                    .ok_or_else(|| anyhow!("the wallet `{file}` isn't open"))?;
                match &wallet.sync {
                    SyncView::NoUtxoIndex => {
                        bail!("the node has no UTXO index (start it with --utxoindex)")
                    }
                    SyncView::Error(e) => bail!("{e}"),
                    SyncView::Synced if wallet.accounts.iter().all(|a| a.balance.is_some()) => {
                        return Ok(());
                    }
                    _ => {}
                }
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "the wallet didn't sync with the node within {}s",
                    timeout.as_secs()
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            self.refresh(file).await;
        }
    }

    // ---- history ----

    pub async fn history(
        &self,
        file: &str,
        account: &str,
        start: u64,
        count: u64,
    ) -> Result<(Vec<HistoryRow>, u64)> {
        let (handle, acc) = self.account(file, account)?;
        let store = handle
            .wallet
            .store()
            .as_transaction_record_store()
            .map_err(err)?;
        let binding = Binding::Account(*acc.id());
        let range = store
            .load_range(
                &binding,
                &handle.network,
                None,
                start as usize..(start + count) as usize,
            )
            .await
            .map_err(err)?;
        let meta = WalletMeta::load(&WalletMeta::path(&self.folder, file)).unwrap_or_default();
        let daa = handle.wallet.current_daa_score();
        let prefix = Prefix::from(handle.network);
        let (own, siblings) = self.address_owners(file, account).await;
        let rows = range
            .transactions
            .iter()
            .map(|r| {
                let mut row = history_row(r, daa, prefix);
                mark_transfer(&mut row, &own, &siblings);
                row.label = meta
                    .labels
                    .get(LabelKind::Transaction, &row.txid)
                    .map(str::to_string);
                row
            })
            .collect();
        Ok((rows, range.total))
    }

    /// An account's own addresses, and those of the wallet's other accounts each with
    /// its account's name, from the views on show: tells a payment to a sibling
    /// account from one leaving the wallet.
    async fn address_owners(
        &self,
        file: &str,
        account: &str,
    ) -> (HashSet<String>, HashMap<String, String>) {
        let app = self.app.read().await;
        let Some(w) = app.wallets.open.get(file) else {
            return (HashSet::new(), HashMap::new());
        };
        let own = w
            .account(account)
            .map(|a| a.addresses.iter().map(|x| x.address.clone()).collect())
            .unwrap_or_default();
        let siblings = w
            .accounts
            .iter()
            .filter(|a| a.id != account)
            .flat_map(|a| {
                let name = a.display_name();
                a.addresses
                    .iter()
                    .map(move |x| (x.address.clone(), name.clone()))
            })
            .collect();
        (own, siblings)
    }

    /// What an account's history says, reading only the records new since last time.
    async fn history_facts(&self, handle: &Handle, acc: &Arc<dyn Account>) -> HistoryFacts {
        let mut cache = handle.facts.lock().await;
        let facts = cache.entry(acc.id().to_string()).or_default();
        let Ok(store) = handle.wallet.store().as_transaction_record_store() else {
            return facts.clone();
        };
        let binding = Binding::Account(*acc.id());
        let ids: Vec<_> = match store.transaction_id_iter(&binding, &handle.network).await {
            Ok(stream) => match stream.try_collect().await {
                Ok(ids) => ids,
                Err(e) => {
                    tracing::debug!("wallet history ids: {e}");
                    return facts.clone();
                }
            },
            Err(e) => {
                tracing::debug!("wallet history ids: {e}");
                return facts.clone();
            }
        };
        for id in ids {
            if facts.seen.contains(&*id) {
                continue;
            }
            match store.load_single(&binding, &handle.network, &id).await {
                Ok(record) => {
                    facts.absorb(&record);
                    facts.seen.insert(*id);
                }
                Err(e) => tracing::debug!("wallet history record: {e}"),
            }
        }
        facts.clone()
    }

    /// What deserves a second look in a send: where it goes and how much it takes.
    async fn send_warnings(
        &self,
        file: &str,
        handle: &Handle,
        acc: &Arc<dyn Account>,
        draft: &SendDraft,
        preview: &SendPreview,
    ) -> Vec<SendWarning> {
        let mut warnings = Vec::new();
        let destinations: Vec<String> = match &draft.target {
            SendTarget::Outputs(o) => o.iter().map(|(a, _)| a.clone()).collect(),
            SendTarget::Max(a) => vec![a.clone()],
            SendTarget::Consolidate => Vec::new(),
        };
        let account_id = acc.id().to_string();
        // The wallet's own addresses, by the account that has them.
        let (own, change_gap): (HashMap<String, (String, String)>, u32) = {
            let app = self.app.read().await;
            let change_gap = app
                .wallets
                .open
                .get(file)
                .and_then(|w| w.account(&account_id))
                .map_or(0, |a| a.change_gap);
            (
                app.wallets
                    .open
                    .get(file)
                    .map(|w| {
                        w.accounts
                            .iter()
                            .flat_map(|a| {
                                a.addresses.iter().map(move |r| {
                                    (r.address.clone(), (a.id.clone(), a.display_name()))
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                change_gap,
            )
        };
        let sent_to = if destinations.is_empty() {
            HashSet::new()
        } else {
            self.paid_addresses(file, handle)
        };
        let mut seen = HashSet::new();
        for d in destinations {
            let Ok(address) = Address::try_from(d.trim()) else {
                continue;
            };
            let address = address.to_string();
            if !seen.insert(address.clone()) {
                continue;
            }
            match own.get(&address) {
                Some((id, name)) => warnings.push(SendWarning::OwnAddress {
                    address,
                    account: name.clone(),
                    same_account: *id == account_id,
                }),
                None if !sent_to.contains(&address) => {
                    warnings.push(SendWarning::NewAddress { address })
                }
                None => {}
            }
        }
        let spendable = acc.balance().map(|b| b.mature).unwrap_or(0);
        // In u128: a large wallet's amounts times 1000 overflow u64.
        let spend = preview.amount as u128 + preview.fees as u128;
        let (spendable, amount, fees) = (
            spendable as u128,
            preview.amount as u128,
            preview.fees as u128,
        );
        if !matches!(draft.target, SendTarget::Consolidate)
            && spendable > 0
            && spend * 100 >= spendable * LARGE_SHARE_PERCENT as u128
        {
            warnings.push(SendWarning::LargeShare {
                percent: (spend * 100 / spendable).min(100) as u64,
            });
        }
        if amount > 0 && fees * 1000 >= amount * HIGH_FEE_PERMILLE as u128 {
            warnings.push(SendWarning::HighFee {
                permille: (fees * 1000 / amount).min(u64::MAX as u128) as u64,
            });
        }
        if change_gap > GAP_LIMIT {
            warnings.push(SendWarning::ChangeGap { gap: change_gap });
        }
        warnings
    }

    // ---- the views ----

    async fn set_sync(&self, file: &str, sync: SyncView) {
        let mut app = self.app.write().await;
        if let Some(w) = app.wallets.open.get_mut(file) {
            w.sync = sync;
            app.mark_dirty();
        }
    }

    /// Rebuild an open wallet's view from the SDK (and the node's UTXOs for its
    /// addresses, when connected).
    pub async fn refresh(&self, file: &str) {
        let Ok(handle) = self.handle(file) else {
            return;
        };
        match self.snapshot(file, &handle).await {
            Ok(mut view) => {
                let mut app = self.app.write().await;
                // Closed (or closed and opened again) while the snapshot was taken: a
                // view put back now would show a locked wallet's balances, with nothing
                // left to lock. `close` forgets the view under this same lock, after it
                // took the handle out.
                if !self.is_current(file, &handle) {
                    return;
                }
                if let Some(old) = app.wallets.open.get(file) {
                    view.sync = old.sync.clone();
                    if view.daa_score.is_none() {
                        view.daa_score = old.daa_score;
                    }
                }
                // The SDK announces a sync change, not the state it finds on connecting.
                if handle.wallet.is_connected()
                    && !matches!(view.sync, SyncView::NoUtxoIndex | SyncView::Error(_))
                {
                    view.sync = if handle.wallet.is_synced() {
                        SyncView::Synced
                    } else {
                        SyncView::NodeSyncing
                    };
                }
                app.wallets.open.insert(file.to_string(), view);
                app.mark_dirty();
                drop(app);
                self.publish_labels().await;
            }
            Err(e) => tracing::warn!(file, "wallet view: {e:#}"),
        }
    }

    /// Put the open wallets' addresses into the app's label book ("Wallet / Account",
    /// with the wallet's own label), so they show as yours everywhere.
    async fn publish_labels(&self) {
        // Read, change and store under one write lock: every other writer replaces the
        // book as a whole, and a copy taken before one of them would overwrite it.
        let mut app = self.app.write().await;
        let mut map = BTreeMap::new();
        for w in app.wallets.open.values() {
            for a in &w.accounts {
                let base = format!("{} / {}", w.file.display_name(), a.display_name());
                for r in &a.addresses {
                    let name = match &r.label {
                        Some(l) => format!("{base}: {l}"),
                        None => base.clone(),
                    };
                    map.insert(r.address.clone(), name);
                }
            }
        }
        if app.labels.wallet_is(&map) {
            return;
        }
        let mut book = (*app.labels).clone();
        if book.set_wallet(map) {
            app.labels = Arc::new(book);
            app.mark_dirty();
        }
    }

    async fn snapshot(&self, file: &str, handle: &Handle) -> Result<OpenWalletView> {
        let wallet = &handle.wallet;
        let title = wallet.descriptor().and_then(|d| d.title);
        let meta = WalletMeta::load(&WalletMeta::path(&self.folder, file)).unwrap_or_else(|e| {
            tracing::warn!(file, "wallet meta: {e:#}");
            WalletMeta::default()
        });
        let keys = match wallet.clone().as_api().prv_key_data_enumerate().await {
            Ok(keys) => keys
                .iter()
                .map(|k| KeyView {
                    id: k.id.to_string(),
                    name: k.name.clone(),
                    has_passphrase: k.is_encrypted,
                    backed_up: meta.is_backed_up(&k.id.to_string()),
                })
                .collect(),
            Err(e) => {
                tracing::debug!("keys: {e}");
                Vec::new()
            }
        };
        let params = NetworkParams::from(handle.network);
        let daa = wallet.current_daa_score();
        let api = wallet.try_rpc_api().filter(|_| wallet.is_connected());
        let mut accounts = Vec::new();
        let mut coin_file = CoinFile::load(&CoinFile::path(&self.folder, file)).unwrap_or_default();
        // Per account, the frozen UTXOs found spent.
        let mut prune: Vec<(String, Vec<Outpoint>)> = Vec::new();
        for acc in wallet.active_accounts().collect() {
            let id = acc.id().to_string();
            // A malformed entry shows nothing frozen here; a send is refused by `frozen`.
            let frozen = coin_file.frozen(&id).unwrap_or_else(|e| {
                tracing::warn!(file, "coin file: {e:#}");
                BTreeSet::new()
            });
            let mut view = account_view(&acc);
            let mut positions: HashMap<String, (Chain, u32)> = HashMap::new();
            for row in &view.addresses {
                positions.insert(row.address.clone(), (row.chain, row.index));
            }
            if positions.is_empty() {
                for a in acc.account_addresses().unwrap_or_default() {
                    positions.insert(a.to_string(), (Chain::Receive, 0));
                }
            }
            let mature_list = mature_entries(&acc);
            let mature: HashSet<Outpoint> = mature_list.iter().map(outpoint_of).collect();
            // With nothing pending, in stasis or claimed by an outgoing transaction, the
            // mature list is every UTXO the account has, and the node isn't asked.
            let settled = acc.balance().is_some_and(|b| {
                b.pending_utxo_count == 0 && b.stasis_utxo_count == 0 && b.outgoing == 0
            });
            // Whether the node gave the list (the SDK's own may be partial while it
            // scans).
            let mut from_node = false;
            // With frozen UTXOs the node is asked anyway, to tell spent ones apart.
            let entries: Vec<UtxoEntryReference> = match &api {
                Some(api) if !settled || !frozen.is_empty() => {
                    let addresses: Vec<Address> = positions
                        .keys()
                        .filter_map(|a| Address::try_from(a.as_str()).ok())
                        .collect();
                    match api.get_utxos_by_addresses(addresses).await {
                        Ok(list) => {
                            from_node = true;
                            list.into_iter().map(UtxoEntryReference::from).collect()
                        }
                        Err(e) => {
                            tracing::debug!("wallet utxos: {e}");
                            mature_list
                        }
                    }
                }
                _ => mature_list,
            };
            let scanned = acc.balance().is_some();
            let mut rows: Vec<UtxoRow> = entries
                .iter()
                .map(|u| {
                    let outpoint = outpoint_of(u);
                    let state = if mature.contains(&outpoint) {
                        UtxoState::Mature
                    } else {
                        match daa.map(|d| u.maturity(params, d)) {
                            Some(Maturity::Stasis) => UtxoState::Stasis,
                            Some(Maturity::Pending) => UtxoState::Pending,
                            // Claimed by an outgoing transaction, unless the account
                            // hasn't scanned yet (its context is still empty).
                            Some(Maturity::Confirmed) if scanned => UtxoState::Spending,
                            Some(Maturity::Confirmed) => UtxoState::Mature,
                            None => UtxoState::Pending,
                        }
                    };
                    let address = u
                        .utxo
                        .address
                        .as_ref()
                        .map(|a| a.to_string())
                        .unwrap_or_default();
                    UtxoRow {
                        frozen: frozen.contains(&outpoint),
                        chain: positions.get(&address).copied(),
                        address,
                        outpoint,
                        amount: u.amount(),
                        block_daa_score: u.utxo.block_daa_score,
                        is_coinbase: u.utxo.is_coinbase,
                        state,
                        label: None,
                    }
                })
                .collect();
            rows.sort_by(|a, b| {
                b.block_daa_score
                    .cmp(&a.block_daa_score)
                    .then(a.outpoint.cmp(&b.outpoint))
            });
            let mut per_address: BTreeMap<&str, (u64, usize)> = BTreeMap::new();
            for r in &rows {
                let e = per_address.entry(r.address.as_str()).or_default();
                e.0 += r.amount;
                e.1 += 1;
            }
            let facts = self.history_facts(handle, &acc).await;
            for a in &mut view.addresses {
                if let Some((b, n)) = per_address.get(a.address.as_str()) {
                    a.balance = *b;
                    a.utxos = *n;
                }
                a.used = a.utxos > 0 || facts.received_on.contains(&a.address);
                a.label = meta
                    .labels
                    .get(LabelKind::Address, &a.address)
                    .map(str::to_string);
            }
            for u in &mut rows {
                u.label = meta
                    .labels
                    .get(LabelKind::Output, &u.outpoint.to_string())
                    .or_else(|| meta.labels.get(LabelKind::Address, &u.address))
                    .map(str::to_string);
            }
            let receive = view.addresses.iter().filter(|a| a.chain == Chain::Receive);
            view.receive_gap = unused_tail(
                receive.clone().map(|a| a.index).max(),
                receive.filter(|a| a.used).map(|a| a.index).max(),
            );
            let change = view.addresses.iter().filter(|a| a.chain == Chain::Change);
            view.change_gap = unused_tail(
                change.clone().map(|a| a.index).max(),
                change.filter(|a| a.used).map(|a| a.index).max(),
            );
            // A freeze mark goes only once a synced node's lists lacked the outpoint for
            // a good while: a list taken mid-scan, mid-reconnect or from a node still
            // syncing never thaws a coin.
            if from_node && !frozen.is_empty() {
                let unspent: BTreeSet<Outpoint> = rows.iter().map(|r| r.outpoint.clone()).collect();
                let spent = handle
                    .unseen_frozen
                    .lock()
                    .unwrap()
                    .entry(id.clone())
                    .or_default()
                    .observe(
                        &frozen,
                        &unspent,
                        wallet.is_synced(),
                        std::time::Instant::now(),
                    );
                if !spent.is_empty() {
                    tracing::info!(file, count = spent.len(), "frozen UTXOs spent, unfreezing");
                    coin_file.set_frozen(&id, &spent, false);
                    prune.push((id.clone(), spent));
                }
            }
            view.utxos_truncated = rows.len() > MAX_UTXO_ROWS;
            rows.truncate(MAX_UTXO_ROWS);
            view.utxos = rows;
            accounts.push(view);
        }
        if !prune.is_empty() {
            // Applied to the file as it is now, so a freeze another process made since
            // it was read here stays.
            let path = CoinFile::path(&self.folder, file);
            let _ = tokio::task::spawn_blocking(move || {
                CoinFile::update_file(&path, |f| {
                    for (account, spent) in &prune {
                        f.set_frozen(account, spent, false);
                    }
                })
            })
            .await;
        }
        accounts.sort_by(|a, b| {
            a.key_id
                .cmp(&b.key_id)
                .then(a.account_index.cmp(&b.account_index))
                .then(a.id.cmp(&b.id))
        });
        Ok(OpenWalletView {
            file: WalletFile {
                file: file.to_string(),
                title,
            },
            network: handle.network.to_string(),
            keys,
            accounts,
            sync: SyncView::Offline,
            daa_score: daa,
            labels: meta.labels,
        })
    }

    /// Follow a wallet's events: sync state into its view, balance changes into a
    /// refresh, received and confirmed transactions into notices.
    async fn follow_events(
        self: Arc<Self>,
        file: String,
        channel: MultiplexerChannel<Box<Events>>,
    ) {
        let events = channel.receiver.clone();
        let mut dirty = false;
        // When the refresh a dirty event asked for is due: one deadline from the first
        // such event, never pushed back by those after it (the SDK reports the DAA score
        // about ten times a second, so a wait restarted by every event would never end).
        let mut due: Option<tokio::time::Instant> = None;
        loop {
            let event = if dirty {
                let at = *due.get_or_insert_with(|| tokio::time::Instant::now() + REFRESH_DEBOUNCE);
                // The deadline is checked before the channel too: a timeout polls its
                // future first, and a channel with a backlog is always ready.
                let waited = if tokio::time::Instant::now() >= at {
                    None
                } else {
                    tokio::time::timeout_at(at, events.recv()).await.ok()
                };
                match waited {
                    Some(e) => e,
                    None => {
                        dirty = false;
                        due = None;
                        self.refresh(&file).await;
                        continue;
                    }
                }
            } else {
                events.recv().await
            };
            let Ok(event) = event else { break };
            if !matches!(
                *event,
                Events::DaaScoreChange { .. } | Events::Metrics { .. }
            ) {
                tracing::debug!(file, event = ?event.kind(), "wallet event");
            }
            match *event {
                Events::UtxoProcStart => {
                    self.set_sync(&file, SyncView::NodeSyncing).await;
                    // A (re)connect: restart the accounts so they scan on this node.
                    if let Ok(handle) = self.handle(&file) {
                        let wallet = handle.wallet.clone();
                        let guard = wallet.guard();
                        let guard = guard.lock().await;
                        if let Err(e) = wallet.reload(true, &guard).await {
                            tracing::warn!(file, "wallet reload: {e}");
                        }
                    }
                    dirty = true;
                }
                Events::SyncState { sync_state } => {
                    let sync = if matches!(sync_state, SyncState::Synced) {
                        SyncView::Synced
                    } else {
                        SyncView::NodeSyncing
                    };
                    self.set_sync(&file, sync).await;
                    dirty = true;
                }
                Events::UtxoIndexNotEnabled { .. } => {
                    self.set_sync(&file, SyncView::NoUtxoIndex).await
                }
                Events::UtxoProcError { message } => {
                    tracing::warn!(file, "wallet: {message}");
                    self.set_sync(&file, SyncView::Error(message)).await;
                }
                Events::Disconnect { .. } => self.set_sync(&file, SyncView::Connecting).await,
                Events::DaaScoreChange { current_daa_score } => {
                    let mut app = self.app.write().await;
                    if let Some(w) = app.wallets.open.get_mut(&file) {
                        w.daa_score = Some(current_daa_score);
                    }
                }
                // A transaction is announced once: incoming and outgoing ones when first
                // seen (`Pending`), a transfer from another account of the wallet when it
                // arrives (it has no `Pending`), a reorg when it happens.
                Events::Pending { record } | Events::Reorg { record } => {
                    if !record.is_change() {
                        self.notice(&file, &record).await;
                    }
                    dirty = true;
                }
                Events::Maturity { record } => {
                    if matches!(record.kind(), TransactionKind::TransferIncoming) {
                        self.notice(&file, &record).await;
                    }
                    dirty = true;
                }
                Events::Balance { .. }
                | Events::Discovery { .. }
                | Events::AccountCreate { .. }
                | Events::AccountUpdate { .. }
                | Events::AccountActivation { .. }
                | Events::Stasis { .. } => dirty = true,
                _ => {}
            }
        }
    }

    async fn notice(&self, file: &str, record: &TransactionRecord) {
        let account = match &record.binding() {
            Binding::Account(id) => Some(id.to_string()),
            _ => None,
        };
        // An outgoing record paying a sibling account reads as the transfer it is, and
        // the transfer's arrival on that account isn't announced a second time.
        let (unit, mut row, paid_account) = {
            let (own, siblings) = match &account {
                Some(id) => self.address_owners(file, id).await,
                None => (HashSet::new(), HashMap::new()),
            };
            let app = self.app.read().await;
            let network = app
                .wallets
                .open
                .get(file)
                .map(|w| w.network.clone())
                .unwrap_or_default();
            let prefix = self
                .handle(file)
                .map(|h| Prefix::from(h.network))
                .unwrap_or(Prefix::Mainnet);
            let mut row = history_row(record, None, prefix);
            let paid = mark_transfer(&mut row, &own, &siblings);
            (crate::format::kas_unit(&network), row, paid)
        };
        let kind = row.kind;
        let amount = crate::format::format_kas_exact(record.value());
        let text = match kind {
            HistoryKind::TransferOut => format!(
                "Sent {amount} {unit} to {}",
                paid_account.unwrap_or_else(|| "another account".into())
            ),
            k if k.is_incoming() => format!("Received {amount} {unit}"),
            HistoryKind::Outgoing => format!("Sent {amount} {unit}"),
            HistoryKind::Reorg => format!("Reorg: {amount} {unit} returned"),
            _ => return,
        };
        row.addresses.clear();
        let mut app = self.app.write().await;
        let txid = record.id().to_string();
        if kind == HistoryKind::TransferIn
            && app
                .wallets
                .notices
                .iter()
                .any(|n| n.txid.as_deref() == Some(txid.as_str()))
        {
            return;
        }
        let account_name = account.as_ref().and_then(|id| {
            app.wallets
                .open
                .get(file)
                .and_then(|w| w.account(id))
                .map(|a| a.display_name())
        });
        let wallet_name = app
            .wallets
            .open
            .get(file)
            .map(|w| w.file.display_name().to_string())
            .unwrap_or_else(|| file.to_string());
        let text = match account_name {
            Some(a) => format!("{wallet_name} / {a}: {text}"),
            None => format!("{wallet_name}: {text}"),
        };
        tracing::info!(file, "wallet: {}", kind.label());
        app.wallets.push_notice(WalletNotice {
            seq: 0,
            level: NoticeLevel::Activity,
            wallet: file.to_string(),
            account,
            text,
            txid: Some(txid),
            request: None,
        });
        app.mark_dirty();
    }
}

fn mature_entries(acc: &Arc<dyn Account>) -> Vec<UtxoEntryReference> {
    kaspa_wallet_core::utxo::UtxoIterator::new(acc.utxo_context()).collect()
}

fn outpoint_of(u: &UtxoEntryReference) -> Outpoint {
    Outpoint {
        txid: u.utxo.outpoint.transaction_id().to_string(),
        index: u.utxo.outpoint.index(),
    }
}

/// An account's view without its UTXOs (filled by the snapshot).
fn account_view(acc: &Arc<dyn Account>) -> AccountView {
    let kind = acc.account_kind().to_string();
    let derivation = acc.clone().as_derivation_capable().ok();
    let account_index = derivation.as_ref().map(|d| d.account_index());
    let mut addresses = Vec::new();
    if let Some(d) = &derivation {
        let manager = d.derivation();
        for (chain, m, ty) in [
            (
                Chain::Receive,
                manager.receive_address_manager(),
                AddressType::Receive,
            ),
            (
                Chain::Change,
                manager.change_address_manager(),
                AddressType::Change,
            ),
        ] {
            let last = m.index();
            // Legacy (gen0) accounts derive the address index hardened.
            let hardened = if acc.account_kind().as_ref() == "kaspa-legacy-standard" {
                "'"
            } else {
                ""
            };
            let base = derivation_base(
                acc.account_kind().as_ref(),
                d.account_index(),
                d.cosigner_index(),
                ty,
            );
            if let Ok(list) = m.get_range(0..last + 1) {
                for (i, a) in list.into_iter().enumerate() {
                    addresses.push(AddressRow {
                        chain,
                        index: i as u32,
                        path: format!("{base}/{i}{hardened}"),
                        address: a.to_string(),
                        balance: 0,
                        utxos: 0,
                        used: false,
                        label: None,
                    });
                }
            }
        }
    }
    // Watch-only accounts expose their keys directly; HD ones only in their descriptor.
    let xpub = match acc.xpub_keys() {
        Some(keys) => keys.iter().map(|k| k.to_string(None)).collect(),
        None => acc
            .descriptor()
            .ok()
            .and_then(|d| {
                d.properties
                    .get(&AccountDescriptorProperty::XpubKeys)
                    .cloned()
            })
            .map(|v| match v {
                AccountDescriptorValue::XPubKeys(keys) => {
                    keys.iter().map(|k| k.to_string(None)).collect()
                }
                _ => Vec::new(),
            })
            .unwrap_or_default(),
    };
    let balance = acc.balance().map(|b| BalanceView {
        mature: b.mature,
        pending: b.pending,
        outgoing: b.outgoing,
        mature_utxos: b.mature_utxo_count,
        pending_utxos: b.pending_utxo_count,
        stasis_utxos: b.stasis_utxo_count,
    });
    AccountView {
        id: acc.id().to_string(),
        name: acc.name(),
        watch_only: kind.contains("watch"),
        kind,
        account_index,
        key_id: acc.prv_key_data_id().ok().map(|k| k.to_string()),
        balance,
        receive_address: acc.receive_address().ok().map(|a| a.to_string()),
        change_address: acc.change_address().ok().map(|a| a.to_string()),
        xpub,
        addresses,
        utxos: Vec::new(),
        utxos_truncated: false,
        receive_gap: 0,
        change_gap: 0,
    }
}

/// The path of a chain's addresses: the SDK's for the kinds it knows (which panics on
/// others), relative to the extended key for a watch-only account.
/// A key of the wallet's by its id.
async fn key_by_id(wallet: &Arc<Wallet>, key_id: &str) -> Result<PrvKeyDataId> {
    wallet
        .clone()
        .as_api()
        .prv_key_data_enumerate()
        .await
        .map_err(err)?
        .iter()
        .find(|k| k.id.to_string() == key_id)
        .map(|k| k.id)
        .ok_or_else(|| anyhow!("no such key in this wallet"))
}

/// The BIP44 indexes of a key's accounts.
fn account_indexes(wallet: &Arc<Wallet>, key: &PrvKeyDataId) -> BTreeSet<u64> {
    wallet
        .active_accounts()
        .collect()
        .into_iter()
        .filter(|a| a.prv_key_data_id().ok() == Some(key))
        .filter_map(|a| a.as_derivation_capable().ok().map(|d| d.account_index()))
        .collect()
}

/// Create and activate HD accounts on a key at the given indexes, with their names.
async fn create_accounts_at(
    wallet: &Arc<Wallet>,
    wallet_secret: &Secret,
    key: PrvKeyDataId,
    passphrase: Option<Secret>,
    accounts: &[(u64, Option<String>)],
) -> Result<Vec<AccountId>> {
    let guard = wallet.guard();
    let guard = guard.lock().await;
    let mut ids = Vec::new();
    for (index, name) in accounts {
        let account_args = AccountCreateArgs::Bip32 {
            prv_key_data_args: PrvKeyDataArgs::new(key, passphrase.clone()),
            account_args: AccountCreateArgsBip32::new(
                name.clone().filter(|n| !n.trim().is_empty()),
                Some(*index),
            ),
        };
        let account = wallet
            .create_account(wallet_secret, account_args, true, &guard)
            .await
            .map_err(err)?;
        ids.push(*account.id());
    }
    wallet
        .activate_accounts(Some(&ids), &guard)
        .await
        .map_err(err)?;
    Ok(ids)
}

/// A key's data, decrypted with the wallet's password, and the BIP39 passphrase it
/// needs (`None` when it has none; an error when it has one and none was given).
async fn load_key_data(
    wallet: &Arc<Wallet>,
    key_id: &str,
    wallet_secret: &Secret,
    payment_secret: Option<Secret>,
) -> Result<(kaspa_wallet_core::storage::PrvKeyData, Option<Secret>)> {
    let keys = wallet
        .clone()
        .as_api()
        .prv_key_data_enumerate()
        .await
        .map_err(err)?;
    let info = keys
        .iter()
        .find(|k| k.id.to_string() == key_id)
        .ok_or_else(|| anyhow!("no such key in this wallet"))?;
    if info.is_encrypted && payment_secret.is_none() {
        bail!("this key needs its BIP39 passphrase");
    }
    let data = wallet
        .store()
        .as_prv_key_data_store()
        .map_err(err)?
        .load_key_data(wallet_secret, &info.id)
        .await
        .map_err(|e| anyhow!("{e}"))?
        .ok_or_else(|| anyhow!("the key's data is missing from the wallet file"))?;
    Ok((data, payment_secret.filter(|_| info.is_encrypted)))
}

fn derivation_base(kind: &str, account_index: u64, cosigner: u32, ty: AddressType) -> String {
    let chain = match ty {
        AddressType::Receive => 0,
        AddressType::Change => 1,
    };
    match kind {
        "kaspa-bip32-standard" | "kaspa-legacy-standard" | "kaspa-multisig-standard" => {
            build_derivate_path(&kind.into(), account_index, cosigner, ty)
                .map(|p| p.to_string())
                .unwrap_or_default()
        }
        _ => format!("xpub/{chain}"),
    }
}

/// A record's kind as the history shows it.
fn history_kind(r: &TransactionRecord) -> HistoryKind {
    match r.kind() {
        TransactionKind::Reorg => HistoryKind::Reorg,
        TransactionKind::Stasis => HistoryKind::Stasis,
        TransactionKind::Batch => HistoryKind::Batch,
        TransactionKind::Change => HistoryKind::Change,
        TransactionKind::Incoming => HistoryKind::Incoming,
        TransactionKind::Outgoing => HistoryKind::Outgoing,
        TransactionKind::External => HistoryKind::External,
        TransactionKind::TransferIncoming => HistoryKind::TransferIn,
        TransactionKind::TransferOutgoing => HistoryKind::TransferOut,
    }
}

/// An outgoing record whose every payment (its outputs but this account's own change)
/// goes to another account of the wallet is a transfer, as the SDK marks the receiving
/// side (`TransferIncoming`) but not the sending one. Returns the account paid, if so.
fn mark_transfer(
    row: &mut HistoryRow,
    own: &HashSet<String>,
    siblings: &HashMap<String, String>,
) -> Option<String> {
    if row.kind != HistoryKind::Outgoing {
        return None;
    }
    let paid: Vec<&String> = row
        .addresses
        .iter()
        .filter(|a| !own.contains(a.as_str()))
        .collect();
    if paid.is_empty() || !paid.iter().all(|a| siblings.contains_key(a.as_str())) {
        return None;
    }
    row.kind = HistoryKind::TransferOut;
    siblings.get(paid[0].as_str()).cloned()
}

/// A history record as a row: `daa` (the node's current DAA score, if known) decides
/// whether it is still pending, `prefix` reads an outgoing transaction's output addresses.
fn history_row(r: &TransactionRecord, daa: Option<u64>, prefix: Prefix) -> HistoryRow {
    let kind = history_kind(r);
    let received =
        |utxo_entries: &[kaspa_wallet_core::storage::transaction::UtxoRecord]| -> Vec<String> {
            utxo_entries
                .iter()
                .filter_map(|u| u.address.as_ref().map(|a| a.to_string()))
                .collect()
        };
    let (fees, addresses) = match r.transaction_data() {
        TransactionData::Reorg { utxo_entries, .. }
        | TransactionData::Incoming { utxo_entries, .. }
        | TransactionData::Stasis { utxo_entries, .. }
        | TransactionData::External { utxo_entries, .. } => (None, received(utxo_entries)),
        // A transfer from another account of the wallet: where it arrived (its UTXOs),
        // not the sending account's outputs, which hold that account's change too.
        TransactionData::TransferIncoming {
            fees, utxo_entries, ..
        } => (Some(*fees), received(utxo_entries)),
        TransactionData::Batch {
            fees, transaction, ..
        }
        | TransactionData::Outgoing {
            fees, transaction, ..
        }
        | TransactionData::TransferOutgoing {
            fees, transaction, ..
        } => (
            Some(*fees),
            transaction
                .outputs
                .iter()
                .filter_map(|o| {
                    kaspa_txscript::extract_script_pub_key_address(&o.script_public_key, prefix)
                        .ok()
                        .map(|a| a.to_string())
                })
                .collect(),
        ),
        TransactionData::Change { .. } => (None, Vec::new()),
    };
    let mut seen = HashSet::new();
    let addresses: Vec<String> = addresses
        .into_iter()
        .filter(|a| seen.insert(a.clone()))
        .collect();
    let pending = daa
        .is_some_and(|daa| matches!(r.maturity(daa), kaspa_wallet_core::utxo::Maturity::Pending));
    HistoryRow {
        txid: r.id().to_string(),
        kind,
        value: r.value(),
        fees,
        block_daa_score: r.block_daa_score(),
        time_ms: r.unixtime_msec(),
        addresses,
        pending,
        label: None,
    }
}

impl WalletRegistry {
    /// For the tests: an account's id by its BIP44 index.
    #[cfg(test)]
    fn account_by_index(&self, file: &str, index: u64) -> Option<String> {
        let handle = self.handle(file).ok()?;
        handle
            .wallet
            .active_accounts()
            .collect()
            .into_iter()
            .find(|a| {
                a.clone()
                    .as_derivation_capable()
                    .ok()
                    .map(|d| d.account_index())
                    == Some(index)
            })
            .map(|a| a.id().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_password_must_be_long_and_varied() {
        assert!(password_problem("").is_some());
        assert!(password_problem("short1!").is_some());
        assert!(password_problem("aaaaaaaaaaaaaaa").is_some());
        assert!(password_problem("abababababab").is_some());
        assert!(password_problem("correct horse").is_none());
        // Counted in characters, not bytes.
        assert!(password_problem("ééééééééé").is_some());
    }

    #[test]
    fn found_accounts_summary() {
        let found = |last_used, created: Vec<u64>| FoundAccounts {
            discovery: Discovery {
                last_used,
                accounts_searched: 10,
                addresses_per_chain: 100,
                history_checked: true,
            },
            created,
        };
        assert_eq!(found(None, vec![]).summary(), "No used account found");
        assert_eq!(
            found(Some(1), vec![]).summary(),
            "Accounts are used up to 1: the wallet has them all"
        );
        assert_eq!(
            found(Some(4), vec![2, 3, 4]).summary(),
            "Accounts are used up to 4: created 2, 3, 4"
        );
    }

    #[test]
    fn file_names() {
        assert_eq!(file_name_for("My Savings!"), "my-savings");
        assert_eq!(file_name_for("  "), "wallet");
        assert_eq!(file_name_for("a__b"), "a-b");
    }

    #[test]
    fn mnemonics() {
        let m = generate_mnemonic(24).unwrap();
        assert_eq!(m.split_whitespace().count(), 24);
        validate_mnemonic(&m).unwrap();
        validate_mnemonic(&m.to_uppercase()).unwrap();
        assert!(validate_mnemonic("abandon abandon").is_err());
        let m = generate_mnemonic(12).unwrap();
        assert_eq!(m.split_whitespace().count(), 12);
    }

    #[test]
    fn coin_control_selection() {
        assert!(CoinControl::Auto.selected().is_empty());
        let o = Outpoint {
            txid: "ab".repeat(32),
            index: 1,
        };
        assert_eq!(CoinControl::Exactly(vec![o.clone()]).selected(), [o]);
    }

    #[test]
    fn create_wallet_is_redacted() {
        let c = CreateWallet {
            title: "t".into(),
            wallet_secret: Secret::from("hunter2"),
            mnemonic: Secret::from("abandon"),
            passphrase: None,
            accounts: 1,
            backed_up: true,
        };
        let s = format!("{c:?}");
        assert!(!s.contains("hunter2") && !s.contains("abandon"));
    }

    const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    /// The SDK's storage folder is a process global: every test using it shares one.
    fn test_folder() -> PathBuf {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap().keep();
            unsafe {
                kaspa_wallet_core::storage::local::set_default_storage_folder(
                    dir.to_string_lossy().to_string(),
                )
            }
            .unwrap();
            dir
        })
        .clone()
    }

    /// The BIP44 address `m/44'/111111'/<account>'/<chain>/<index>` derived here with
    /// kaspa-bip32 alone, to check the SDK's paths (hardened down to the account).
    fn reference_address(account: u32, chain: u32, index: u32) -> String {
        use kaspa_bip32::{ExtendedPrivateKey, SecretKey};
        let seed = Mnemonic::new(PHRASE, Language::English)
            .unwrap()
            .to_seed("");
        let xprv = ExtendedPrivateKey::<SecretKey>::new(seed).unwrap();
        let path = format!("m/44'/111111'/{account}'/{chain}/{index}")
            .parse()
            .unwrap();
        let child = xprv.derive_path(&path).unwrap();
        let (xonly, _) = child.public_key().public_key().x_only_public_key();
        Address::new(
            kaspa_addresses::Prefix::Testnet,
            kaspa_addresses::Version::PubKey,
            &xonly.serialize(),
        )
        .to_string()
    }

    const PW: &str = "correct horse battery";
    const PW2: &str = "staple horse battery";

    #[tokio::test(flavor = "multi_thread")]
    async fn create_derive_reopen() {
        let folder = test_folder();
        let app = Arc::new(RwLock::new(App::default()));
        let reg = WalletRegistry::with_folder(app.clone(), "testnet-10".into(), folder.clone());
        let file = reg
            .create(CreateWallet {
                title: "Test Wallet".into(),
                wallet_secret: Secret::from(PW),
                mnemonic: Secret::from(PHRASE.to_uppercase()),
                passphrase: None,
                accounts: 2,
                backed_up: false,
            })
            .await
            .unwrap();
        assert_eq!(file, "test-wallet");
        assert!(folder.join("test-wallet.wallet").exists());

        let view = app.read().await.wallets.open.get(&file).cloned().unwrap();
        assert_eq!(view.accounts.len(), 2);
        assert_eq!(view.keys.len(), 1);
        let a0 = &view.accounts[0];
        assert_eq!(a0.account_index, Some(0));
        assert_eq!(
            a0.receive_address.as_deref(),
            Some(reference_address(0, 0, 0).as_str())
        );
        assert_eq!(
            a0.change_address.as_deref(),
            Some(reference_address(0, 1, 0).as_str())
        );
        assert_eq!(a0.addresses[0].path, "m/44'/111111'/0'/0/0");
        assert_eq!(
            view.accounts[1].receive_address.as_deref(),
            Some(reference_address(1, 0, 0).as_str())
        );
        assert!(!a0.xpub.is_empty());
        // Nothing received yet: the one receive address is unused.
        assert_eq!(a0.receive_gap, 1);
        assert!(!a0.addresses[0].used);

        // Not backed up until confirmed; the words come back with the password only.
        assert!(!view.keys[0].backed_up);
        let key = view.keys[0].id.clone();
        assert!(
            reg.recovery_secret(&file, &key, Secret::from("wrong"), None, 1)
                .await
                .is_err()
        );
        let revealed = reg
            .recovery_secret(&file, &key, Secret::from(PW), None, 1)
            .await
            .unwrap();
        assert!(revealed.is_mnemonic());
        assert_eq!(revealed.text, PHRASE);
        reg.mark_backed_up(&file, &key).await.unwrap();
        let view = app.read().await.wallets.open.get(&file).cloned().unwrap();
        assert!(view.keys[0].backed_up);

        // A message signed with an address's key verifies against the address alone.
        let id0 = reg.account_by_index(&file, 0).unwrap();
        let addr0 = reference_address(0, 0, 0);
        let sig = reg
            .sign_message(&file, &id0, &addr0, "hello", Secret::from(PW), None)
            .await
            .unwrap();
        assert!(super::super::message::verify(&addr0, "hello", &sig).unwrap());
        assert!(
            reg.sign_message(
                &file,
                &id0,
                &reference_address(1, 0, 0),
                "x",
                Secret::from(PW),
                None
            )
            .await
            .is_err(),
            "another account's address"
        );

        // Labels show on the rows, in the app's label book and in a BIP329 export.
        reg.set_label(&file, LabelKind::Address, &addr0, "Donations")
            .await
            .unwrap();
        let view = app.read().await.wallets.open.get(&file).cloned().unwrap();
        assert_eq!(
            view.account(&id0).unwrap().addresses[0].label.as_deref(),
            Some("Donations")
        );
        let book = app.read().await.labels.clone();
        let label = book.get(&addr0).unwrap();
        assert_eq!(label.source, crate::labels::LabelSource::Wallet);
        assert_eq!(label.name, "Test Wallet / Account 0: Donations");
        let exported = reg.export_bip329(&file).await.unwrap();
        assert!(exported.contains("\"addr\"") && exported.contains("\"xpub\""));
        assert!(
            reg.history_csv(&file, &id0)
                .await
                .unwrap()
                .starts_with("time_utc,txid")
        );

        // The next receive address is index 1 of the receive chain.
        let id0 = reg.account_by_index(&file, 0).unwrap();
        let next = reg.new_address(&file, &id0, Chain::Receive).await.unwrap();
        assert_eq!(next, reference_address(0, 0, 1));
        let next = reg.new_address(&file, &id0, Chain::Change).await.unwrap();
        assert_eq!(next, reference_address(0, 1, 1));
        let view = app.read().await.wallets.open.get(&file).cloned().unwrap();
        let rows = &view.account(&id0).unwrap().addresses;
        assert_eq!(rows.len(), 4);
        assert!(
            rows.iter().any(|r| r.chain == Chain::Change
                && r.index == 1
                && r.path == "m/44'/111111'/0'/1/1")
        );

        // A third account goes to the next free index.
        let key = view.keys[0].id.clone();
        reg.create_account(&file, Secret::from(PW), &key, None, Some("Savings".into()))
            .await
            .unwrap();
        let view = app.read().await.wallets.open.get(&file).cloned().unwrap();
        let a2 = view
            .accounts
            .iter()
            .find(|a| a.account_index == Some(2))
            .unwrap();
        assert_eq!(a2.display_name(), "Savings");
        assert_eq!(
            a2.receive_address.as_deref(),
            Some(reference_address(2, 0, 0).as_str())
        );

        // A second process can't open it while it is open here.
        assert!(reg.lock_file(&file).is_err());

        reg.close(&file).await.unwrap();
        assert!(app.read().await.wallets.open.is_empty());
        assert!(reg.open(&file, Secret::from("wrong")).await.is_err());
        assert!(!reg.is_open(&file));
        reg.open(&file, Secret::from(PW)).await.unwrap();
        let view = app.read().await.wallets.open.get(&file).cloned().unwrap();
        assert_eq!(view.accounts.len(), 3);
        // The derivation indices were kept.
        assert_eq!(view.account(&id0).unwrap().addresses.len(), 4);
        assert!(
            reg.list()
                .await
                .unwrap()
                .iter()
                .any(|f| f.file == file && f.title.as_deref() == Some("Test Wallet"))
        );

        // A watch-only account from the first account's xpub derives the same addresses.
        let xpub = view.account(&id0).unwrap().xpub[0].clone();
        reg.import_xpub(&file, Secret::from(PW), Some("Watch".into()), xpub)
            .await
            .unwrap();
        let view = app.read().await.wallets.open.get(&file).cloned().unwrap();
        let watch = view.accounts.iter().find(|a| a.watch_only).unwrap();
        assert_eq!(
            watch.receive_address.as_deref(),
            Some(reference_address(0, 0, 0).as_str())
        );

        // Freezing is kept beside the wallet.
        let o = Outpoint {
            txid: "ef".repeat(32),
            index: 0,
        };
        reg.set_frozen(&file, &id0, vec![o.clone()], true)
            .await
            .unwrap();
        assert!(reg.frozen(&file, &id0).unwrap().contains(&o));

        // The wallet file has a copy, taken once it read whole.
        assert!(folder.join("test-wallet.wallet.bak").exists());

        // Paid addresses count only when sealed with the wallet's password: a forged
        // entry in the meta file doesn't silence the "never sent to it" warning.
        let handle = reg.handle(&file).unwrap();
        let meta_path = WalletMeta::path(&folder, &file);
        // Nothing is taken as paid from the SDK's transaction records, which anyone
        // with access to the folder can add to: the list starts empty.
        assert!(reg.paid_addresses(&file, &handle).is_empty());
        let paid = reference_address(5, 0, 0);
        reg.remember_paid(&file, &handle, vec![paid.clone()]).await;
        WalletMeta::update_file(&meta_path, |m| {
            m.paid.insert("kaspa:forged".into(), "00".repeat(32));
        })
        .unwrap();
        let known = reg.paid_addresses(&file, &handle);
        assert!(known.contains(&paid) && !known.contains("kaspa:forged"));

        // A weak new password is refused; a password change keeps the seals.
        assert!(
            reg.change_secret(&file, Secret::from(PW), Secret::from("short"))
                .await
                .is_err()
        );
        reg.change_secret(&file, Secret::from(PW), Secret::from(PW2))
            .await
            .unwrap();
        assert!(reg.paid_addresses(&file, &handle).contains(&paid));
        drop(handle);

        // A wallet file whose (unencrypted) address index was pushed absurdly high is
        // refused before the SDK derives that far.
        reg.close_all().await;
        let path = folder.join("test-wallet.wallet");
        let mut storage: kaspa_wallet_core::storage::local::WalletStorage =
            borsh::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for m in &mut storage.metadata {
            m.indexes = Some(kaspa_wallet_core::derivation::AddressDerivationMeta::new(
                5_000_000, 0,
            ));
        }
        std::fs::write(&path, borsh::to_vec(&storage).unwrap()).unwrap();
        let refused = reg.open(&file, Secret::from(PW2)).await.unwrap_err();
        assert!(format!("{refused:#}").contains("address index"));
        assert!(!reg.is_open(&file));

        // A wrong password on a file that differs from its copy (any used wallet's
        // does) but still reads whole never points to the copy: copying it over would
        // roll the wallet back.
        let wrong = reg
            .open(&file, Secret::from("not the password"))
            .await
            .unwrap_err();
        assert!(!format!("{wrong:#}").contains(".wallet.bak"), "{wrong:#}");

        // A view left behind for a wallet that isn't open goes with a close.
        app.write()
            .await
            .wallets
            .open
            .insert(file.clone(), view.clone());
        reg.close(&file).await.unwrap();
        assert!(!app.read().await.wallets.open.contains_key(&file));

        reg.delete(&file).await.unwrap();
        assert!(!folder.join("test-wallet.wallet").exists());
        assert!(!folder.join("test-wallet.wallet.bak").exists());
    }

    /// A folder that can't be written fails an import; it once tried name after name
    /// without end, taking every lock failure for a name in use.
    #[cfg(unix)]
    #[tokio::test]
    async fn import_into_a_read_only_folder_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("mine.wallet");
        std::fs::write(&source, b"x").unwrap();
        let folder = dir.path().join("wallets");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        let app = Arc::new(RwLock::new(App::default()));
        let reg = WalletRegistry::with_folder(app, "testnet-10".into(), folder.clone());
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(10), reg.import_file(&source))
                .await;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.expect("the import must end").is_err());
    }

    fn address(prefix: Prefix) -> String {
        Address::new(prefix, kaspa_addresses::Version::PubKey, &[7u8; 32]).to_string()
    }

    #[test]
    fn destinations() {
        let mainnet = NetworkId::from_str("mainnet").unwrap();
        let dest = |t: &SendTarget| WalletRegistry::destination(mainnet, t, None);
        assert!(dest(&SendTarget::Outputs(vec![])).is_err());
        assert!(dest(&SendTarget::Outputs(vec![("nope".into(), 1)])).is_err());
        assert!(dest(&SendTarget::Outputs(vec![(address(Prefix::Mainnet), 0)])).is_err());
        assert!(dest(&SendTarget::Outputs(vec![(address(Prefix::Mainnet), 1)])).is_ok());
        assert!(matches!(
            dest(&SendTarget::Consolidate).unwrap(),
            PaymentDestination::Change
        ));
    }

    #[test]
    fn destinations_on_another_network_are_refused() {
        let mainnet = NetworkId::from_str("mainnet").unwrap();
        let testnet = address(Prefix::Testnet);
        let e = WalletRegistry::destination(
            mainnet,
            &SendTarget::Outputs(vec![(testnet.clone(), 1)]),
            None,
        )
        .unwrap_err();
        assert!(e.to_string().contains("kaspatest"), "{e}");
        assert!(WalletRegistry::destination(mainnet, &SendTarget::Max(testnet), Some(1)).is_err());
        let tn10 = NetworkId::from_str("testnet-10").unwrap();
        assert!(
            WalletRegistry::destination(
                tn10,
                &SendTarget::Outputs(vec![(address(Prefix::Testnet), 1)]),
                None
            )
            .is_ok()
        );
    }

    #[test]
    fn review_mismatches() {
        let op = |i| Outpoint {
            txid: "ab".repeat(32),
            index: i,
        };
        let reviewed = SendPreview {
            amount: 100,
            fees: 5,
            transactions: 1,
            inputs: vec![op(0), op(1)],
            ..Default::default()
        };
        // The order of the inputs and coin control's total don't matter.
        let same = SendPreview {
            inputs: vec![op(1), op(0)],
            selected_total: Some(1),
            ..reviewed.clone()
        };
        assert_eq!(review_mismatch(&reviewed, &same), None);
        for changed in [
            SendPreview {
                amount: 99,
                ..reviewed.clone()
            },
            SendPreview {
                fees: 6,
                ..reviewed.clone()
            },
            SendPreview {
                transactions: 2,
                ..reviewed.clone()
            },
            SendPreview {
                inputs: vec![op(0), op(2)],
                ..reviewed.clone()
            },
        ] {
            assert!(
                review_mismatch(&reviewed, &changed).is_some(),
                "{changed:?}"
            );
        }
    }

    /// A generator's fees as a model: a base fee, a change output costing more, change
    /// below `dust` added to the fees.
    fn model(total: u64, base: u64, change_cost: u64, dust: u64, a: u64) -> Option<u64> {
        let rest = total.checked_sub(a)?.checked_sub(base)?;
        if rest <= change_cost + dust {
            Some(0)
        } else {
            Some(rest - change_cost)
        }
    }

    async fn max_of(total: u64, start: u64, base: u64, change_cost: u64, dust: u64) -> u64 {
        let runs = std::cell::Cell::new(0);
        let found = search_max(total, start, |a| {
            runs.set(runs.get() + 1);
            std::future::ready(Ok(model(total, base, change_cost, dust, a)))
        })
        .await
        .unwrap();
        assert!(runs.get() <= MAX_SEARCH_RUNS, "{} runs", runs.get());
        found
    }

    #[tokio::test]
    async fn max_send_finds_the_largest_amount() {
        let total = 50_000_000_000;
        // Started below (a consolidation cost more), at, and above (it cost less).
        for start in [total - 2_000, total - 5_000, total - 9_000, total - 300_000] {
            for (base, change_cost, dust) in [(2_000, 500, 0), (2_000, 500, 20_000), (7_000, 0, 1)]
            {
                assert_eq!(
                    max_of(total, start, base, change_cost, dust).await,
                    total - base,
                    "start {start}, base {base}, change {change_cost}, dust {dust}"
                );
            }
        }
        // Nothing fits.
        let e = search_max(1_000, 500, |_| std::future::ready(Ok(None))).await;
        assert!(e.is_err());
    }

    /// A generator over synthetic UTXOs, built with the fee setting a send uses.
    fn simulated(
        values: &[u64],
        destination: PaymentDestination,
        priority_fee: u64,
    ) -> Result<Built> {
        use kaspa_addresses::Version;
        let network = NetworkId::from_str("testnet-10").unwrap();
        let change = Address::new(Prefix::Testnet, Version::PubKey, &[7u8; 32]);
        let entries: Vec<UtxoEntryReference> = values
            .iter()
            .map(|v| UtxoEntryReference::simulated_with_address(*v, &change))
            .collect();
        let order = entries.iter().map(outpoint_of).collect();
        let total = values.iter().sum();
        let fees = fees_for(&destination, priority_fee)?;
        let settings = GeneratorSettings::try_new_with_iterator(
            network,
            Box::new(entries.into_iter()),
            None,
            change.clone(),
            1,
            1,
            destination,
            None,
            fees,
            None,
            None,
        )
        .map_err(err)?;
        Ok(Built {
            generator: Generator::try_new(settings, None, None).map_err(err)?,
            total,
            order,
            change,
        })
    }

    fn payee() -> Address {
        Address::new(
            Prefix::Testnet,
            kaspa_addresses::Version::PubKey,
            &[9u8; 32],
        )
    }

    #[tokio::test]
    async fn consolidation_generates() {
        // The SDK refuses a sweep with any fee setting but `None`: a consolidation (and
        // a Max send's first estimate) failed every time before.
        let built = simulated(&[500_000_000; 5], PaymentDestination::Change, 0).unwrap();
        let run = WalletRegistry::run_to_end(&built).await.unwrap();
        assert_eq!(run.inputs.len(), 5);
        assert!(
            run.payments.is_empty(),
            "a consolidation pays only the change"
        );
        assert!(run.summary.aggregate_fees > 0);
        assert!(simulated(&[500_000_000; 5], PaymentDestination::Change, 1_000).is_err());
    }

    #[tokio::test]
    async fn payments_are_the_final_outputs_but_change() {
        let to = payee();
        let destination = PaymentOutputs::from((to.clone(), 300_000_000)).into();
        let built = simulated(&[500_000_000; 3], destination, 10_000).unwrap();
        let run = WalletRegistry::run_to_end(&built).await.unwrap();
        assert_eq!(run.payments, vec![(to.to_string(), 300_000_000)]);
    }

    #[tokio::test]
    async fn max_send_fits_a_real_generator() {
        let values = [700_000_000u64, 300_000_000, 123_456_789];
        let total: u64 = values.iter().sum();
        let sweep = simulated(&values, PaymentDestination::Change, 0).unwrap();
        let fees = WalletRegistry::run_to_end(&sweep)
            .await
            .unwrap()
            .summary
            .aggregate_fees;
        let to = payee();
        let leftover = |amount: u64| {
            let to = to.clone();
            async move {
                let built =
                    simulated(&values, PaymentOutputs::from((to, amount)).into(), 0).unwrap();
                Ok(WalletRegistry::run_to_end(&built).await.ok().map(|run| {
                    total.saturating_sub(amount.saturating_add(run.summary.aggregate_fees))
                }))
            }
        };
        let max = search_max(total, total - fees, leftover).await.unwrap();
        // It fits and one sompi more doesn't. (What it leaves over goes back as change:
        // with these inputs a smaller change output, or none, breaks the storage mass
        // limit.)
        assert!(leftover(max).await.unwrap().is_some());
        assert_eq!(leftover(max + 1).await.unwrap(), None);
        // Equal inputs: what can't be sent stays as a small change output.
        let even = [400_000_000u64; 4];
        let total: u64 = even.iter().sum();
        let fit = |amount: u64| {
            let to = to.clone();
            async move {
                let built = simulated(&even, PaymentOutputs::from((to, amount)).into(), 0).unwrap();
                Ok(WalletRegistry::run_to_end(&built).await.ok().map(|run| {
                    total.saturating_sub(amount.saturating_add(run.summary.aggregate_fees))
                }))
            }
        };
        let max = search_max(total, total - 400_000, fit).await.unwrap();
        let left = fit(max).await.unwrap().expect("max fits");
        assert!(left < total / 100, "{left} left over");
        assert_eq!(fit(max + 1).await.unwrap(), None);
    }

    #[tokio::test]
    async fn pskb_summaries_refuse_what_could_drain_the_account() {
        use crate::wallet::pskb;
        use kaspa_consensus_core::hashing::sighash_type::SIG_HASH_NONE;
        let to = payee();
        let destination = PaymentOutputs::from((to.clone(), 300_000_000)).into();
        let built = simulated(&[500_000_000; 2], destination, 0).unwrap();
        let change = built.change.clone();
        let run = WalletRegistry::run_to_end(&built).await.unwrap();
        let bundle = pskb::from_pending(&run.transactions).unwrap();
        let own = |a: &Address| *a == change;
        let copy = || kaspa_wallet_pskt::bundle::Bundle(bundle.0.clone());
        let s = pskb::summarize(&bundle, Prefix::Testnet, own).unwrap();
        assert_eq!(s.transactions.len(), 1);
        assert_eq!(s.foreign_inputs, 0);
        assert!(s.refusal().is_none());
        let external: Vec<_> = s.external_outputs().collect();
        assert_eq!(external.len(), 1);
        assert_eq!(external[0].address, Some(to.to_string()));
        assert_eq!(external[0].amount, 300_000_000);
        assert!(s.transactions[0].outputs.iter().any(|o| o.own));
        // A round trip through the text form reads the same.
        let text = pskb::to_text(&bundle).unwrap();
        let again = pskb::summarize(&pskb::parse(&text).unwrap(), Prefix::Testnet, own).unwrap();
        assert_eq!(again, s);

        // A sighash type that leaves the outputs unsigned.
        let mut loose = copy();
        loose.0[0].inputs[0].sighash_type = SIG_HASH_NONE;
        assert!(pskb::summarize(&loose, Prefix::Testnet, own).is_err());

        // An earlier transaction paying outside the account is shown, and refused.
        let mut two = copy();
        two.0.push(bundle.0[0].clone());
        let s = pskb::summarize(&two, Prefix::Testnet, own).unwrap();
        assert_eq!(s.external_outputs().count(), 2);
        assert!(s.refusal().unwrap().contains("transaction 1 of 2"));

        // Inputs that aren't the account's.
        let s = pskb::summarize(&bundle, Prefix::Testnet, |_| false).unwrap();
        assert!(s.refusal().is_some());

        // Outputs worth more than the inputs, and amounts that overflow.
        let mut rich = copy();
        rich.0[0].outputs[0].amount = u64::MAX;
        assert!(pskb::summarize(&rich, Prefix::Testnet, own).is_err());
        let mut no_entry = copy();
        no_entry.0[0].inputs[0].utxo_entry = None;
        assert!(pskb::summarize(&no_entry, Prefix::Testnet, own).is_err());
    }

    #[test]
    fn review_compares_payments() {
        let reviewed = SendPreview {
            amount: 5,
            fees: 1,
            transactions: 1,
            payments: vec![("kaspatest:a".into(), 5)],
            ..Default::default()
        };
        let swapped = SendPreview {
            payments: vec![("kaspatest:b".into(), 5)],
            ..reviewed.clone()
        };
        assert!(review_mismatch(&reviewed, &swapped).is_some());
        assert!(review_mismatch(&reviewed, &reviewed.clone()).is_none());
    }
}
