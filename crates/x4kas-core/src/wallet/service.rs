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
use kaspa_consensus_core::network::NetworkId;
use kaspa_wallet_core::account::Account;
use kaspa_wallet_core::account::descriptor::{AccountDescriptorProperty, AccountDescriptorValue};
use kaspa_wallet_core::derivation::build_derivate_path;
use kaspa_wallet_core::events::{Events, SyncState};
use kaspa_wallet_core::prelude::{
    AccountCreateArgs, AccountCreateArgsBip32, AccountCreateArgsBip32Watch, EncryptionKind, Fees,
    PaymentDestination, PaymentOutput, PaymentOutputs, PrvKeyDataArgs, PrvKeyDataCreateArgs,
    Secret, TransactionRecord, Wallet, WalletCreateArgs,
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

use super::coins::CoinFile;
use super::meta::{LabelKind, WalletMeta};
use super::privacy::{OutputFacts, PrivacyReport, change_exposure};
use super::receive::unused_tail;
use super::state::PskbDone;
use super::state::*;
use crate::app::App;
use crate::controller::RemoteTarget;
use crate::index::IndexStore;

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

/// The folder of the wallet files.
pub fn storage_dir() -> PathBuf {
    crate::config::data_dir().join(super::WALLETS_DIR)
}

/// Point the wallet SDK at [`storage_dir`]. Call once, first thing in `main`, before the
/// runtime starts: the SDK keeps the folder in a global.
pub fn init_storage() -> Result<()> {
    let dir = storage_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let folder = dir.to_string_lossy().to_string();
    // SAFETY: called once from `main` before any thread or wallet exists.
    unsafe { kaspa_wallet_core::storage::local::set_default_storage_folder(folder) }
        .map_err(|e| anyhow!("{e}"))?;
    Ok(())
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
}

/// What an account's transaction records say about addresses: the account's own that
/// received something, and those it paid.
#[derive(Debug, Clone, Default)]
struct HistoryFacts {
    /// The records read so far.
    seen: HashSet<kaspa_consensus_core::tx::TransactionId>,
    received_on: HashSet<String>,
    sent_to: HashSet<String>,
}

impl HistoryFacts {
    fn absorb(&mut self, record: &TransactionRecord, prefix: Prefix) {
        let (entries, transaction) = match record.transaction_data() {
            TransactionData::Reorg { .. } => return,
            TransactionData::Incoming { utxo_entries, .. }
            | TransactionData::External { utxo_entries, .. }
            | TransactionData::Stasis { utxo_entries, .. }
            | TransactionData::Change { utxo_entries, .. } => (utxo_entries, None),
            TransactionData::Outgoing {
                utxo_entries,
                transaction,
                ..
            }
            | TransactionData::Batch {
                utxo_entries,
                transaction,
                ..
            }
            | TransactionData::TransferOutgoing {
                utxo_entries,
                transaction,
                ..
            }
            | TransactionData::TransferIncoming {
                utxo_entries,
                transaction,
                ..
            } => (utxo_entries, Some(transaction)),
        };
        for u in entries {
            if let Some(a) = &u.address {
                self.received_on.insert(a.to_string());
            }
        }
        if let Some(tx) = transaction
            && matches!(
                record.kind(),
                TransactionKind::Outgoing | TransactionKind::TransferOutgoing
            )
        {
            for o in &tx.outputs {
                if let Ok(a) =
                    kaspa_txscript::extract_script_pub_key_address(&o.script_public_key, prefix)
                {
                    self.sent_to.insert(a.to_string());
                }
            }
        }
    }
}

impl Handle {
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

/// A generator over a draft's inputs.
struct Built {
    generator: Generator,
    /// What the candidate inputs hold.
    total: u64,
    /// The candidate inputs, in the order the generator takes them.
    order: Vec<Outpoint>,
}

/// A generator run to its end.
struct Generated {
    summary: GeneratorSummary,
    transactions: Vec<PendingTransaction>,
    /// The account's UTXOs the transactions spend, in the generator's order.
    inputs: Vec<Outpoint>,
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

fn err(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{e}")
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
        let wallet =
            Wallet::try_with_rpc(None, Wallet::local_store().map_err(err)?, None).map_err(err)?;
        let list = wallet.store().wallet_list().await.map_err(err)?;
        let mut files: Vec<WalletFile> = list
            .into_iter()
            .map(|d| WalletFile {
                file: d.filename.trim_end_matches(".wallet").to_string(),
                title: d.title,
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
        std::fs::create_dir_all(&self.folder)?;
        let path = self.folder.join(format!("{file}.wallet.lock"));
        let lock = std::fs::File::create(&path)?;
        match lock.try_lock() {
            Ok(()) => Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("the wallet `{file}` is open in another x4kas process")
            }
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    fn new_wallet(&self, network: NetworkId) -> Result<Arc<Wallet>> {
        let store = Wallet::local_store().map_err(err)?;
        Ok(Wallet::try_with_rpc(None, store, Some(network))
            .map_err(err)?
            .to_arc())
    }

    /// Create a wallet file with a key from `args.mnemonic` and its HD accounts, and leave
    /// it open.
    pub async fn create(self: &Arc<Self>, args: CreateWallet) -> Result<String> {
        let network = self.network()?;
        let base = file_name_for(&args.title);
        let existing: HashSet<String> = self.list().await?.into_iter().map(|f| f.file).collect();
        let mut file = base.clone();
        let mut n = 2;
        while existing.contains(&file) {
            file = format!("{base}-{n}");
            n += 1;
        }
        let lock = self.lock_file(&file)?;
        let wallet = self.new_wallet(network)?;
        let mnemonic = Secret::from(normalize_phrase(args.mnemonic.as_str().map_err(err)?));
        Mnemonic::new(mnemonic.as_str().map_err(err)?, Language::English)
            .map_err(|e| anyhow!("not a valid mnemonic: {e}"))?;
        let create = WalletCreateArgs::new(
            Some(args.title.clone()),
            Some(file.clone()),
            EncryptionKind::XChaCha20Poly1305,
            None,
            false,
        );
        wallet
            .create_wallet(&args.wallet_secret, create)
            .await
            .map_err(err)?;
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
            self.mark_backed_up(&file, &key_id.to_string()).await?;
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
        tracing::info!(file, accounts = args.accounts.max(1), "wallet created");
        self.register(&file, wallet, lock, network).await?;
        self.refresh_files().await;
        Ok(file)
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
        let mut file = file_name_for(name);
        let mut n = 2;
        while self.folder.join(format!("{file}.wallet")).exists() {
            file = format!("{}-{n}", file_name_for(name));
            n += 1;
        }
        std::fs::create_dir_all(&self.folder)?;
        std::fs::copy(source, self.folder.join(format!("{file}.wallet")))
            .with_context(|| format!("copy {}", source.display()))?;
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
            wallet
                .open(&secret, Some(file.to_string()), Default::default(), &guard)
                .await
                .map_err(|e| anyhow!("{e}"))?;
        }
        tracing::info!(file, "wallet opened");
        self.register(file, wallet, lock, network).await
    }

    /// Track an open wallet: start it, connect it and follow its events.
    async fn register(
        self: &Arc<Self>,
        file: &str,
        wallet: Arc<Wallet>,
        lock: std::fs::File,
        network: NetworkId,
    ) -> Result<()> {
        let handle = Arc::new(Handle {
            wallet: wallet.clone(),
            client: StdMutex::new(None),
            _lock: lock,
            events: StdMutex::new(None),
            network,
            started: Default::default(),
            facts: Default::default(),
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
        {
            let guard = wallet.guard();
            let guard = guard.lock().await;
            wallet.activate_accounts(None, &guard).await.map_err(err)?;
        }
        self.app.write().await.wallets.selected = Some(file.to_string());
        self.refresh(file).await;
        Ok(())
    }

    /// Point a wallet at the node (or at none) and start it.
    async fn bind(&self, handle: &Handle, target: Option<&RemoteTarget>) {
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
                app.wallets.notice = Some(format!(
                    "Closed `{file}`: it was opened on {}; open it again on this network",
                    handle.network
                ));
                continue;
            }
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

    pub async fn close(&self, file: &str) -> Result<()> {
        let handle = self.open.lock().unwrap().remove(file);
        let Some(handle) = handle else { return Ok(()) };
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
        Ok(())
    }

    pub async fn change_secret(&self, file: &str, old: Secret, new: Secret) -> Result<()> {
        let handle = self.handle(file)?;
        handle
            .wallet
            .clone()
            .as_api()
            .wallet_change_secret(old, new)
            .await
            .map_err(err)?;
        tracing::info!(file, "wallet password changed");
        Ok(())
    }

    /// Move a closed wallet's file (and its coin and meta files) into `trash/` beside it.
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
            format!("{file}.coins.toml"),
            format!("{file}.meta.toml"),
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
        let wallet = handle.wallet.clone();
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
            .load_key_data(&wallet_secret, &info.id)
            .await
            .map_err(|e| anyhow!("{e}"))?
            .ok_or_else(|| anyhow!("the key's data is missing from the wallet file"))?;
        let payment = payment_secret.filter(|_| info.is_encrypted);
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
        Ok(())
    }

    /// Create an HD account on one of the wallet's keys, at `index` or the next free one.
    pub async fn create_account(
        &self,
        file: &str,
        wallet_secret: Secret,
        key_id: &str,
        passphrase: Option<Secret>,
        name: Option<String>,
        index: Option<u64>,
    ) -> Result<String> {
        let handle = self.handle(file)?;
        let wallet = &handle.wallet;
        let keys = wallet
            .clone()
            .as_api()
            .prv_key_data_enumerate()
            .await
            .map_err(err)?;
        let key = keys
            .iter()
            .find(|k| k.id.to_string() == key_id)
            .ok_or_else(|| anyhow!("no such key in this wallet"))?;
        let index = match index {
            Some(i) => Some(i),
            None => {
                // The next index past the key's highest, not its account count.
                let used: Vec<u64> = wallet
                    .active_accounts()
                    .collect()
                    .into_iter()
                    .filter(|a| a.prv_key_data_id().ok() == Some(&key.id))
                    .filter_map(|a| a.as_derivation_capable().ok().map(|d| d.account_index()))
                    .collect();
                Some(used.iter().max().map(|m| m + 1).unwrap_or(0))
            }
        };
        let guard = wallet.guard();
        let guard = guard.lock().await;
        let account_args = AccountCreateArgs::Bip32 {
            prv_key_data_args: PrvKeyDataArgs::new(key.id, passphrase),
            account_args: AccountCreateArgsBip32::new(name.filter(|n| !n.trim().is_empty()), index),
        };
        let account = wallet
            .create_account(&wallet_secret, account_args, true, &guard)
            .await
            .map_err(err)?;
        let id = *account.id();
        wallet
            .activate_accounts(Some(&[id]), &guard)
            .await
            .map_err(err)?;
        drop(guard);
        tracing::info!(file, index, "account created");
        self.refresh(file).await;
        Ok(id.to_string())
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
        self.set_busy(file, Some("Scanning addresses…")).await;
        let result = acc.clone().scan(window, depth).await.map_err(err);
        self.set_busy(file, None).await;
        result?;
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
    ) -> Result<u32> {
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
        let phrase = Secret::from(normalize_phrase(mnemonic.as_str().map_err(err)?));
        let result = wallet
            .scan_bip44_accounts(phrase, passphrase, address_extent, account_extent)
            .await;
        let _ = client.disconnect().await;
        result.map_err(err)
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

    fn frozen(&self, file: &str, account: &str) -> BTreeSet<Outpoint> {
        CoinFile::load(&CoinFile::path(&self.folder, file))
            .map(|f| f.frozen(account))
            .unwrap_or_else(|e| {
                tracing::warn!(file, "coin file: {e:#}");
                BTreeSet::new()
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
        let low = estimate
            .low_buckets
            .first()
            .map(|b| b.feerate)
            .unwrap_or(1.0);
        let normal = estimate
            .normal_buckets
            .first()
            .map(|b| b.feerate)
            .unwrap_or(low);
        Ok(FeeRates {
            low,
            normal,
            priority: estimate.priority_bucket.feerate,
        })
    }

    /// The inputs a draft may use, mature only: (the iterator's entries, the priority ones).
    fn inputs(
        &self,
        file: &str,
        acc: &Arc<dyn Account>,
        coins: &CoinControl,
    ) -> Result<(
        Vec<UtxoEntryReference>,
        Option<Vec<UtxoEntryReference>>,
        u64,
    )> {
        let mature = mature_entries(acc);
        let frozen = self.frozen(file, &acc.id().to_string());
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

    fn generator(
        &self,
        handle: &Handle,
        file: &str,
        acc: &Arc<dyn Account>,
        draft: &SendDraft,
        destination: PaymentDestination,
        signer: Option<Arc<Signer>>,
    ) -> Result<Built> {
        let (iter, priority, total) = self.inputs(file, acc, &draft.coins)?;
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
            acc.change_address().map_err(err)?,
            acc.sig_op_count(),
            acc.minimum_signatures(),
            destination,
            draft.fee_rate,
            Fees::SenderPays(draft.priority_fee),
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
        Ok(Generated {
            summary: built.generator.summary(),
            transactions,
            inputs,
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
    ) -> Result<Option<u64>> {
        let destination = Self::destination(handle.network, &draft.target, Some(amount))?;
        let built = self.generator(handle, file, acc, draft, destination, None)?;
        match Self::run_to_end(&built).await {
            Ok(run) => Ok(Some(
                built
                    .total
                    .saturating_sub(amount + run.summary.aggregate_fees),
            )),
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
    ) -> Result<u64> {
        let consolidation =
            self.generator(handle, file, acc, draft, PaymentDestination::Change, None)?;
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
            self.max_leftover(handle, file, acc, draft, a)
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
                let outputs = outputs
                    .iter()
                    .map(|(a, amount)| {
                        if *amount == 0 {
                            bail!("an output has no amount");
                        }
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
            SendTarget::Outputs(o) => o.iter().map(|(_, a)| a).sum(),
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
            warnings: Vec::new(),
            privacy: None,
        }
    }

    /// What a draft would do, without signing.
    pub async fn estimate(&self, file: &str, draft: &SendDraft) -> Result<SendPreview> {
        let (handle, acc) = self.account(file, &draft.account)?;
        let max = match &draft.target {
            SendTarget::Max(_) => Some(self.fit_max(&handle, file, &acc, draft).await?),
            _ => None,
        };
        let destination = Self::destination(handle.network, &draft.target, max)?;
        let built = self.generator(&handle, file, &acc, draft, destination, None)?;
        let run = Self::run_to_end(&built).await?;
        let mut preview = Self::preview(draft, max, built.total, &run);
        preview.warnings = self
            .send_warnings(file, &handle, &acc, draft, &preview)
            .await;
        preview.privacy = Some(self.privacy_report(file, &handle, &acc, draft, &run).await);
        Ok(preview)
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

    /// Sign and submit the send `reviewed` previews, and nothing else: its inputs, and
    /// for a "Max" send its amount, are pinned, and it fails without submitting anything
    /// when the transactions generated differ from the review (the UTXOs or the fee rate
    /// changed). Progress goes to `app.wallets.send`.
    pub async fn send(
        &self,
        file: &str,
        draft: &SendDraft,
        reviewed: &SendPreview,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    ) -> Result<(Vec<String>, u64, u64)> {
        let (handle, acc) = self.account(file, &draft.account)?;
        let lock = self.send_lock(file, &acc.id().to_string());
        let _sending = lock.lock().await;
        if handle.wallet.try_rpc_api().is_none() || !handle.wallet.is_connected() {
            bail!("the wallet isn't connected to a node");
        }
        if reviewed.inputs.is_empty() {
            bail!("the reviewed send has no inputs; review it again");
        }
        let frozen = self.frozen(file, &acc.id().to_string());
        let picked: BTreeSet<&Outpoint> = draft.coins.selected().iter().collect();
        if reviewed
            .inputs
            .iter()
            .any(|o| frozen.contains(o) && !picked.contains(o))
        {
            bail!("a UTXO of this send was frozen since the review; review it again");
        }
        let pinned = pinned(draft, reviewed);
        let keydata = acc
            .prv_key_data(wallet_secret)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let signer = Arc::new(Signer::new(acc.clone(), keydata, payment_secret));
        let destination = Self::destination(handle.network, &pinned.target, None)?;
        let built = self.generator(&handle, file, &acc, &pinned, destination, Some(signer))?;
        let run = Self::run_to_end(&built).await?;
        let generated = Self::preview(&pinned, None, built.total, &run);
        if let Some(diff) = review_mismatch(reviewed, &generated) {
            bail!("the send changed since the review ({diff}); review it again");
        }
        let api = handle.wallet.rpc_api();
        let mut txids = Vec::new();
        for tx in &run.transactions {
            tx.try_sign().map_err(err)?;
            let id = tx.try_submit(&api).await.map_err(err)?;
            tracing::debug!(txid = %id, "wallet transaction submitted");
            txids.push(id.to_string());
            let mut app = self.app.write().await;
            app.wallets.send.insert(
                file.to_string(),
                SendStatus::Sending {
                    submitted: txids.len(),
                },
            );
            app.mark_dirty();
        }
        tracing::info!(file, transactions = txids.len(), "wallet send submitted");
        Ok((txids, generated.fees, generated.amount))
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
        let rows = range
            .transactions
            .iter()
            .map(|r| {
                let mut row = history_row(r);
                row.label = meta
                    .labels
                    .get(LabelKind::Transaction, &row.txid)
                    .map(str::to_string);
                row
            })
            .collect();
        Ok((rows, range.total))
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
        let prefix = Prefix::from(handle.network);
        for id in ids {
            if facts.seen.contains(&*id) {
                continue;
            }
            match store.load_single(&binding, &handle.network, &id).await {
                Ok(record) => {
                    facts.absorb(&record, prefix);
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
        let own: HashMap<String, (String, String)> = {
            let app = self.app.read().await;
            app.wallets
                .open
                .get(file)
                .map(|w| {
                    w.accounts
                        .iter()
                        .flat_map(|a| {
                            a.addresses
                                .iter()
                                .map(move |r| (r.address.clone(), (a.id.clone(), a.display_name())))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut sent_to: HashSet<String> = HashSet::new();
        if !destinations.is_empty() {
            for a in handle.wallet.active_accounts().collect() {
                sent_to.extend(self.history_facts(handle, &a).await.sent_to);
            }
        }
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
        let spend = preview.amount + preview.fees;
        if !matches!(draft.target, SendTarget::Consolidate)
            && spendable > 0
            && spend * 100 >= spendable * LARGE_SHARE_PERCENT
        {
            warnings.push(SendWarning::LargeShare {
                percent: (spend * 100 / spendable).min(100),
            });
        }
        if preview.amount > 0 && preview.fees * 1000 >= preview.amount * HIGH_FEE_PERMILLE {
            warnings.push(SendWarning::HighFee {
                permille: preview.fees * 1000 / preview.amount,
            });
        }
        warnings
    }

    // ---- the views ----

    async fn set_busy(&self, file: &str, what: Option<&str>) {
        let mut app = self.app.write().await;
        match what {
            Some(w) => app.wallets.busy.insert(file.to_string(), w.to_string()),
            None => app.wallets.busy.remove(file),
        };
        app.mark_dirty();
    }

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
        let (map, mut book) = {
            let app = self.app.read().await;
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
            (map, (*app.labels).clone())
        };
        if book.set_wallet(map) {
            let mut app = self.app.write().await;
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
        // Per account, its UTXOs now, when frozen ones were spent.
        let mut prune: Vec<(String, BTreeSet<Outpoint>)> = Vec::new();
        for acc in wallet.active_accounts().collect() {
            let id = acc.id().to_string();
            let frozen = coin_file.frozen(&id);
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
            // Whether the list is every UTXO (not the mature ones alone).
            let mut complete = settled;
            let entries: Vec<UtxoEntryReference> = match &api {
                Some(api) if !settled => {
                    let addresses: Vec<Address> = positions
                        .keys()
                        .filter_map(|a| Address::try_from(a.as_str()).ok())
                        .collect();
                    match api.get_utxos_by_addresses(addresses).await {
                        Ok(list) => {
                            complete = true;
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
            if complete && !frozen.is_empty() {
                let unspent: BTreeSet<Outpoint> = rows.iter().map(|r| r.outpoint.clone()).collect();
                if coin_file.retain_unspent(&id, &unspent) {
                    prune.push((id.clone(), unspent));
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
                    for (account, unspent) in &prune {
                        f.retain_unspent(account, unspent);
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
        loop {
            let event = if dirty {
                match tokio::time::timeout(REFRESH_DEBOUNCE, events.recv()).await {
                    Ok(e) => e,
                    Err(_) => {
                        dirty = false;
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
        let row = history_row(record);
        let amount = crate::format::format_sompi_exact(row.value as i64);
        let text = match row.kind {
            k if k.is_incoming() => format!("Received {amount} KAS"),
            HistoryKind::Outgoing | HistoryKind::TransferOut => format!("Sent {amount} KAS"),
            HistoryKind::Reorg => format!("Reorg: {amount} KAS returned"),
            _ => return,
        };
        let account = match &record.binding() {
            Binding::Account(id) => Some(id.to_string()),
            _ => None,
        };
        let mut app = self.app.write().await;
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
        tracing::info!(file, "wallet: {}", row.kind.label());
        app.wallets.push_notice(WalletNotice {
            seq: 0,
            wallet: file.to_string(),
            account,
            text,
            txid: Some(row.txid),
        });
        app.mark_dirty();
    }
}

/// Power-user features: labels, exports, message signing, offline signing (PSKB),
/// replacing a stuck transaction, and the privacy check.
impl WalletRegistry {
    // ---- labels ----

    /// Set (or with an empty `label`, remove) a wallet label.
    pub async fn set_label(
        &self,
        file: &str,
        kind: LabelKind,
        key: &str,
        label: &str,
    ) -> Result<()> {
        let path = WalletMeta::path(&self.folder, file);
        let (key, label) = (key.to_string(), label.to_string());
        tokio::task::spawn_blocking(move || {
            WalletMeta::update_file(&path, |m| m.labels.set(kind, &key, &label))
        })
        .await??;
        self.refresh(file).await;
        Ok(())
    }

    /// The wallet's labels as a BIP329 file: its labels, frozen outputs and accounts.
    pub async fn export_bip329(&self, file: &str) -> Result<String> {
        let handle = self.handle(file)?;
        let meta = WalletMeta::load(&WalletMeta::path(&self.folder, file))?;
        let coins = CoinFile::load(&CoinFile::path(&self.folder, file))?;
        let mut frozen = Vec::new();
        let mut accounts = Vec::new();
        for acc in handle.wallet.active_accounts().collect() {
            frozen.extend(coins.frozen(&acc.id().to_string()));
            let view = account_view(&acc);
            let name = view.display_name();
            for x in view.xpub {
                accounts.push((x, name.clone()));
            }
        }
        super::bip329::export(&meta.labels, &frozen, &accounts)
    }

    /// Apply a BIP329 file: its labels, and freezes for the outputs it marks unspendable
    /// that are UTXOs of an account here. Returns a line saying what it did.
    pub async fn import_bip329(&self, file: &str, text: &str) -> Result<String> {
        let import = super::bip329::parse(text)?;
        let path = WalletMeta::path(&self.folder, file);
        let labels = import.labels.clone();
        tokio::task::spawn_blocking(move || {
            WalletMeta::update_file(&path, |m| {
                for (kind, key, label) in &labels {
                    m.labels.set(*kind, key, label);
                }
            })
        })
        .await??;
        // Freeze each output under the account that holds it.
        let owners: HashMap<Outpoint, String> = {
            let app = self.app.read().await;
            app.wallets
                .open
                .get(file)
                .map(|w| {
                    w.accounts
                        .iter()
                        .flat_map(|a| a.utxos.iter().map(|u| (u.outpoint.clone(), a.id.clone())))
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut by_account: BTreeMap<String, Vec<Outpoint>> = BTreeMap::new();
        let mut unknown = 0;
        for o in &import.frozen {
            match owners.get(o) {
                Some(a) => by_account.entry(a.clone()).or_default().push(o.clone()),
                None => unknown += 1,
            }
        }
        let mut frozen = 0;
        for (account, outpoints) in by_account {
            frozen += outpoints.len();
            self.set_frozen(file, &account, outpoints, true).await?;
        }
        self.refresh(file).await;
        tracing::info!(
            file,
            labels = import.labels.len(),
            frozen,
            "BIP329 labels imported"
        );
        let mut line = format!(
            "Imported {} label{}",
            import.labels.len(),
            if import.labels.len() == 1 { "" } else { "s" }
        );
        if frozen > 0 {
            line.push_str(&format!(", froze {frozen} UTXOs"));
        }
        if unknown > 0 {
            line.push_str(&format!(
                ", {unknown} unspendable outputs aren't UTXOs here"
            ));
        }
        if import.skipped > 0 {
            line.push_str(&format!(", skipped {} other records", import.skipped));
        }
        Ok(line)
    }

    /// An account's whole history as CSV (for accounting): time, transaction, kind,
    /// amounts in sompi and KAS, fees, addresses and the wallet's label.
    pub async fn history_csv(&self, file: &str, account: &str) -> Result<String> {
        let (handle, acc) = self.account(file, account)?;
        let store = handle
            .wallet
            .store()
            .as_transaction_record_store()
            .map_err(err)?;
        let binding = Binding::Account(*acc.id());
        let total = store
            .load_range(&binding, &handle.network, None, 0..0)
            .await
            .map_err(err)?
            .total as usize;
        let range = store
            .load_range(&binding, &handle.network, None, 0..total)
            .await
            .map_err(err)?;
        let meta = WalletMeta::load(&WalletMeta::path(&self.folder, file)).unwrap_or_default();
        let mut rows: Vec<HistoryRow> = range.transactions.iter().map(|r| history_row(r)).collect();
        rows.sort_by(|a, b| {
            a.time_ms
                .cmp(&b.time_ms)
                .then(a.block_daa_score.cmp(&b.block_daa_score))
        });
        let field = crate::index::export::csv_field;
        let mut out = String::from(
            "time_utc,txid,kind,value_sompi,value_kas,fees_sompi,fees_kas,daa_score,addresses,label\n",
        );
        for r in rows {
            let label = meta
                .labels
                .get(LabelKind::Transaction, &r.txid)
                .unwrap_or("");
            let sign = if r.kind.is_incoming() { "" } else { "-" };
            out.push_str(&format!(
                "{},{},{},{sign}{},{sign}{},{},{},{},{},{}\n",
                r.time_ms.map(crate::format::format_utc).unwrap_or_default(),
                r.txid,
                field(r.kind.label()),
                r.value,
                crate::format::format_sompi_exact(r.value as i64),
                r.fees.map(|f| f.to_string()).unwrap_or_default(),
                r.fees
                    .map(|f| crate::format::format_sompi_exact(f as i64))
                    .unwrap_or_default(),
                r.block_daa_score,
                field(&r.addresses.join(" ")),
                field(label),
            ));
        }
        Ok(out)
    }

    // ---- messages ----

    /// Sign a message with the key of one of the account's addresses; the signature as hex.
    pub async fn sign_message(
        &self,
        file: &str,
        account: &str,
        address: &str,
        message: &str,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    ) -> Result<String> {
        let (_, acc) = self.account(file, account)?;
        if acc.clone().as_derivation_capable().is_err() {
            bail!("this account can't sign messages");
        }
        let address = Address::try_from(address.trim()).map_err(|e| anyhow!("{e}"))?;
        let keydata = acc
            .prv_key_data(wallet_secret)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let keys = acc
            .clone()
            .create_address_private_keys(&keydata, &payment_secret, &[&address])
            .map_err(|_| anyhow!("{address} isn't an address of this account"))?;
        let (_, key) = keys
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("{address} isn't an address of this account"))?;
        tracing::info!(file, "message signed");
        super::message::sign(message, &key.secret_bytes())
    }

    // ---- offline signing (PSKB) ----

    /// The unsigned bundle of a reviewed send (a watch-only account's too), with its
    /// inputs and amount pinned as a send pins them.
    pub async fn pskb_create(
        &self,
        file: &str,
        draft: &SendDraft,
        reviewed: &SendPreview,
    ) -> Result<PskbDone> {
        let (handle, acc) = self.account(file, &draft.account)?;
        if reviewed.inputs.is_empty() {
            bail!("the reviewed send has no inputs; review it again");
        }
        let pinned = pinned(draft, reviewed);
        let destination = Self::destination(handle.network, &pinned.target, None)?;
        let built = self.generator(&handle, file, &acc, &pinned, destination, None)?;
        let run = Self::run_to_end(&built).await?;
        let generated = Self::preview(&pinned, None, built.total, &run);
        if let Some(diff) = review_mismatch(reviewed, &generated) {
            bail!("the send changed since the review ({diff}); review it again");
        }
        let bundle = super::pskb::from_pending(&run.transactions)?;
        tracing::info!(file, transactions = run.transactions.len(), "PSKB created");
        Self::bundle_done(&bundle, handle.network)
    }

    fn bundle_done(
        bundle: &kaspa_wallet_pskt::bundle::Bundle,
        network: NetworkId,
    ) -> Result<PskbDone> {
        Ok(PskbDone::Bundle {
            text: super::pskb::to_text(bundle)?,
            summary: super::pskb::summarize(bundle, Prefix::from(network))?,
        })
    }

    /// What a bundle does, read for the wallet's network.
    pub fn pskb_read(&self, file: &str, text: &str) -> Result<PskbDone> {
        let handle = self.handle(file)?;
        Self::bundle_done(&super::pskb::parse(text)?, handle.network)
    }

    /// Sign a bundle with an account's keys (no node needed).
    pub async fn pskb_sign(
        &self,
        file: &str,
        account: &str,
        text: &str,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    ) -> Result<PskbDone> {
        let (handle, acc) = self.account(file, account)?;
        let bundle = super::pskb::parse(text)?;
        // The inputs may sit past the addresses this wallet derived itself.
        if let Ok(d) = acc.clone().as_derivation_capable() {
            let manager = d.derivation();
            for m in [
                manager.receive_address_manager(),
                manager.change_address_manager(),
            ] {
                let depth = (m.index() + 1).max(PSKB_SIGN_DEPTH);
                m.get_range(0..depth).map_err(err)?;
            }
        }
        let signed = acc
            .clone()
            .pskb_sign(&bundle, wallet_secret, payment_secret, None)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        tracing::info!(file, "PSKB signed");
        Self::bundle_done(&signed, handle.network)
    }

    /// Submit a signed bundle's transactions.
    pub async fn pskb_broadcast(&self, file: &str, account: &str, text: &str) -> Result<PskbDone> {
        let (handle, acc) = self.account(file, account)?;
        if handle.wallet.try_rpc_api().is_none() || !handle.wallet.is_connected() {
            bail!("the wallet isn't connected to a node");
        }
        let bundle = super::pskb::parse(text)?;
        let summary = super::pskb::summarize(&bundle, Prefix::from(handle.network))?;
        if !summary.is_signed() {
            bail!(
                "{} of {} inputs aren't signed yet",
                summary.inputs - summary.signed_inputs,
                summary.inputs
            );
        }
        let ids = acc
            .clone()
            .pskb_broadcast(&bundle)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        if ids.len() != summary.transactions {
            bail!(
                "only {} of {} transactions were submitted (see the log)",
                ids.len(),
                summary.transactions
            );
        }
        tracing::info!(file, transactions = ids.len(), "PSKB broadcast");
        self.refresh(file).await;
        Ok(PskbDone::Broadcast {
            txids: ids.iter().map(|i| i.to_string()).collect(),
        })
    }

    // ---- replace by fee ----

    /// Replace an outgoing transaction still in the mempool with one paying `fee_rate`:
    /// the same inputs and payments, the change smaller by the extra fee. Without
    /// `secrets` only the fees are worked out: `(old fees, new fees, txid)`, the txid set
    /// once submitted.
    pub async fn speed_up(
        &self,
        file: &str,
        account: &str,
        txid: &str,
        fee_rate: f64,
        secrets: Option<(Secret, Option<Secret>)>,
    ) -> Result<(u64, u64, Option<String>)> {
        let (handle, acc) = self.account(file, account)?;
        let lock = self.send_lock(file, &acc.id().to_string());
        let _sending = lock.lock().await;
        if handle.wallet.try_rpc_api().is_none() || !handle.wallet.is_connected() {
            bail!("the wallet isn't connected to a node");
        }
        let api = handle.wallet.rpc_api();
        let id = kaspa_consensus_core::tx::TransactionId::from_str(txid.trim())
            .map_err(|e| anyhow!("{txid}: {e}"))?;
        let entry = api.get_mempool_entry(id, false, false).await.map_err(|_| {
            anyhow!("the transaction isn't in the node's mempool (already accepted, or dropped)")
        })?;
        let tx = entry.transaction;
        let prefix = Prefix::from(handle.network);
        // The account's addresses, the change chain apart.
        let (addresses, change): (Vec<Address>, HashSet<String>) = {
            let app = self.app.read().await;
            let view = app
                .wallets
                .open
                .get(file)
                .and_then(|w| w.account(&acc.id().to_string()))
                .ok_or_else(|| anyhow!("no such account in this wallet"))?;
            (
                view.addresses
                    .iter()
                    .filter_map(|r| Address::try_from(r.address.as_str()).ok())
                    .collect(),
                view.addresses
                    .iter()
                    .filter(|r| r.chain == Chain::Change)
                    .map(|r| r.address.clone())
                    .collect(),
            )
        };
        let wanted: HashSet<(String, u32)> = tx
            .inputs
            .iter()
            .map(|i| {
                (
                    i.previous_outpoint.transaction_id.to_string(),
                    i.previous_outpoint.index,
                )
            })
            .collect();
        let entries: Vec<UtxoEntryReference> = api
            .get_utxos_by_addresses(addresses)
            .await
            .map_err(err)?
            .into_iter()
            .map(UtxoEntryReference::from)
            .filter(|u| {
                wanted.contains(&(
                    u.utxo.outpoint.transaction_id().to_string(),
                    u.utxo.outpoint.index(),
                ))
            })
            .collect();
        if entries.len() != wanted.len() {
            bail!(
                "not every input of the transaction is this account's: it can't be replaced from here"
            );
        }
        let mut payments = Vec::new();
        let mut change_address = None;
        for o in &tx.outputs {
            let address =
                kaspa_txscript::extract_script_pub_key_address(&o.script_public_key, prefix)
                    .map_err(|e| anyhow!("an output: {e}"))?;
            if change.contains(&address.to_string()) && change_address.is_none() {
                change_address = Some(address);
            } else {
                payments.push(PaymentOutput::new(address, o.value));
            }
        }
        let destination = if payments.is_empty() {
            PaymentDestination::Change
        } else {
            PaymentOutputs { outputs: payments }.into()
        };
        let change_address = match change_address {
            Some(a) => a,
            None => acc.change_address().map_err(err)?,
        };
        let signer = match &secrets {
            Some((wallet_secret, payment_secret)) => {
                let keydata = acc
                    .prv_key_data(wallet_secret.clone())
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
                Some(
                    Arc::new(Signer::new(acc.clone(), keydata, payment_secret.clone()))
                        as Arc<dyn kaspa_wallet_core::tx::SignerT>,
                )
            }
            None => None,
        };
        let settings = GeneratorSettings::try_new_with_iterator(
            handle.network,
            Box::new(entries.into_iter()),
            None,
            change_address,
            acc.sig_op_count(),
            acc.minimum_signatures(),
            destination,
            Some(fee_rate),
            Fees::SenderPays(0),
            (!tx.payload.is_empty()).then(|| tx.payload.clone()),
            None,
        )
        .map_err(err)?;
        let generator = Generator::try_new(settings, signer, None).map_err(err)?;
        let mut stream = generator.stream();
        let mut generated = Vec::new();
        while let Some(t) = stream.try_next().await.map_err(err)? {
            generated.push(t);
        }
        let [replacement] = generated.as_slice() else {
            bail!("at this fee rate the replacement needs more than one transaction");
        };
        let new_fees = replacement.fees();
        if new_fees <= entry.fee {
            bail!(
                "at {fee_rate} sompi/gram the fees ({}) aren't above the original's ({}): pick a higher rate",
                crate::format::format_sompi_exact(new_fees as i64),
                crate::format::format_sompi_exact(entry.fee as i64)
            );
        }
        if secrets.is_none() {
            return Ok((entry.fee, new_fees, None));
        }
        replacement.try_sign().map_err(err)?;
        let response = api
            .submit_transaction_replacement(replacement.rpc_transaction())
            .await
            .map_err(|e| anyhow!("the node refused the replacement: {e}"))?;
        tracing::info!(file, "transaction replaced");
        // The SDK still counts the replaced transaction as outgoing: scan the account
        // again so its balance follows the node.
        if let Err(e) = acc.clone().scan(None, None).await {
            tracing::debug!("rescan after a replacement: {e}");
        }
        self.refresh(file).await;
        Ok((
            entry.fee,
            new_fees,
            Some(response.transaction_id.to_string()),
        ))
    }

    // ---- privacy ----

    /// What a send's transactions reveal: the addresses its inputs link, and how its
    /// change stands out in the final transaction.
    async fn privacy_report(
        &self,
        file: &str,
        handle: &Handle,
        acc: &Arc<dyn Account>,
        draft: &SendDraft,
        run: &Generated,
    ) -> PrivacyReport {
        let prefix = Prefix::from(handle.network);
        let ours: HashSet<&Outpoint> = run.inputs.iter().collect();
        let mut input_addresses: BTreeSet<String> = BTreeSet::new();
        let mut input_version = None;
        for t in &run.transactions {
            for u in t.utxo_entries().values() {
                if ours.contains(&outpoint_of(u))
                    && let Some(a) = &u.utxo.address
                {
                    input_version.get_or_insert(a.version as u8);
                    input_addresses.insert(a.to_string());
                }
            }
        }
        let input_addresses: Vec<String> = input_addresses.into_iter().collect();
        let used: HashSet<String> = {
            let app = self.app.read().await;
            app.wallets
                .open
                .get(file)
                .map(|w| {
                    w.accounts
                        .iter()
                        .flat_map(|a| a.addresses.iter().filter(|r| r.used))
                        .map(|r| r.address.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        let change_address = acc.change_address().ok().map(|a| a.to_string());
        let outputs: Vec<(String, u64, u8)> = run
            .transactions
            .last()
            .map(|t| {
                t.transaction()
                    .outputs
                    .iter()
                    .filter_map(|o| {
                        kaspa_txscript::extract_script_pub_key_address(&o.script_public_key, prefix)
                            .ok()
                            .map(|a| (a.to_string(), o.value, a.version as u8))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let store = self
            .index
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade());
        let (already_linked, known) = match store {
            Some(store) => {
                let inputs = input_addresses.clone();
                let payments: Vec<String> = outputs
                    .iter()
                    .filter(|(a, ..)| Some(a) != change_address.as_ref())
                    .map(|(a, ..)| a.clone())
                    .collect();
                tokio::task::spawn_blocking(move || -> Result<(Option<bool>, HashSet<String>)> {
                    let ks = store.clusters();
                    let mut roots = HashSet::new();
                    let mut all_known = true;
                    for a in &inputs {
                        match store.lookup(a)? {
                            Some(id) => {
                                roots.insert(crate::index::cluster::root_of(ks, id)?);
                            }
                            None => all_known = false,
                        }
                    }
                    let mut known = HashSet::new();
                    for a in payments {
                        if store.lookup(&a)?.is_some() {
                            known.insert(a);
                        }
                    }
                    Ok((Some(all_known && roots.len() <= 1), known))
                })
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or((None, HashSet::new()))
            }
            None => (None, HashSet::new()),
        };
        let change = if matches!(draft.target, SendTarget::Consolidate) {
            None
        } else {
            let facts: Vec<OutputFacts> = outputs
                .into_iter()
                .map(|(address, amount, version)| {
                    let is_change = Some(&address) == change_address.as_ref();
                    // Ours: fresh unless used. A payment's: from the index when there is
                    // one; without, never treated as fresher than the change.
                    let fresh = if is_change {
                        !used.contains(&address)
                    } else {
                        already_linked.is_some() && !known.contains(&address)
                    };
                    OutputFacts {
                        address,
                        amount,
                        version,
                        fresh,
                        is_change,
                    }
                })
                .collect();
            change_exposure(input_version, &facts)
        };
        PrivacyReport {
            input_addresses: input_addresses.clone(),
            already_linked: (input_addresses.len() > 1)
                .then_some(already_linked)
                .flatten(),
            change,
        }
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
                        path: format!("{base}/{i}"),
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
    }
}

/// The path of a chain's addresses: the SDK's for the kinds it knows (which panics on
/// others), relative to the extended key for a watch-only account.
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

fn history_row(r: &TransactionRecord) -> HistoryRow {
    let kind = match r.kind() {
        TransactionKind::Reorg => HistoryKind::Reorg,
        TransactionKind::Stasis => HistoryKind::Stasis,
        TransactionKind::Batch => HistoryKind::Batch,
        TransactionKind::Change => HistoryKind::Change,
        TransactionKind::Incoming => HistoryKind::Incoming,
        TransactionKind::Outgoing => HistoryKind::Outgoing,
        TransactionKind::External => HistoryKind::External,
        TransactionKind::TransferIncoming => HistoryKind::TransferIn,
        TransactionKind::TransferOutgoing => HistoryKind::TransferOut,
    };
    let (fees, addresses) = match r.transaction_data() {
        TransactionData::Reorg { utxo_entries, .. }
        | TransactionData::Incoming { utxo_entries, .. }
        | TransactionData::Stasis { utxo_entries, .. }
        | TransactionData::External { utxo_entries, .. } => (
            None,
            utxo_entries
                .iter()
                .filter_map(|u| u.address.as_ref().map(|a| a.to_string()))
                .collect(),
        ),
        TransactionData::Batch { fees, .. }
        | TransactionData::Outgoing { fees, .. }
        | TransactionData::TransferIncoming { fees, .. }
        | TransactionData::TransferOutgoing { fees, .. } => (Some(*fees), Vec::new()),
        TransactionData::Change { .. } => (None, Vec::new()),
    };
    let mut addresses: Vec<String> = addresses;
    addresses.dedup();
    HistoryRow {
        txid: r.id().to_string(),
        kind,
        value: r.value(),
        fees,
        block_daa_score: r.block_daa_score(),
        time_ms: r.unixtime_msec(),
        addresses,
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

    #[tokio::test(flavor = "multi_thread")]
    async fn create_derive_reopen() {
        let folder = test_folder();
        let app = Arc::new(RwLock::new(App::default()));
        let reg = WalletRegistry::with_folder(app.clone(), "testnet-10".into(), folder.clone());
        let file = reg
            .create(CreateWallet {
                title: "Test Wallet".into(),
                wallet_secret: Secret::from("pw"),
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
            .recovery_secret(&file, &key, Secret::from("pw"), None, 1)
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
            .sign_message(&file, &id0, &addr0, "hello", Secret::from("pw"), None)
            .await
            .unwrap();
        assert!(super::super::message::verify(&addr0, "hello", &sig).unwrap());
        assert!(
            reg.sign_message(
                &file,
                &id0,
                &reference_address(1, 0, 0),
                "x",
                Secret::from("pw"),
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
        reg.create_account(
            &file,
            Secret::from("pw"),
            &key,
            None,
            Some("Savings".into()),
            None,
        )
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
        reg.open(&file, Secret::from("pw")).await.unwrap();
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
        reg.import_xpub(&file, Secret::from("pw"), Some("Watch".into()), xpub)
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
        assert!(reg.frozen(&file, &id0).contains(&o));

        reg.close_all().await;
        reg.delete(&file).await.unwrap();
        assert!(!folder.join("test-wallet.wallet").exists());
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
}
