//! What the frontends show of the wallets: plain views built from the SDK's types by
//! the registry ([`super::WalletRegistry`]), kept in `App.wallets`. No secret is ever
//! stored here.

use std::collections::BTreeMap;

/// A wallet file in the wallets folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletFile {
    /// The file's name without its extension: the wallet's identity.
    pub file: String,
    pub title: Option<String>,
}

impl WalletFile {
    pub fn display_name(&self) -> &str {
        self.title
            .as_deref()
            .filter(|t| !t.is_empty())
            .unwrap_or(&self.file)
    }
}

/// A BIP32 key (a mnemonic) a wallet holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyView {
    /// The key's id as hex.
    pub id: String,
    pub name: Option<String>,
    /// Whether it needs a BIP39 passphrase (the payment secret) to sign.
    pub has_passphrase: bool,
    /// Whether the user confirmed writing its recovery phrase down (`<file>.meta.toml`).
    pub backed_up: bool,
}

/// An account's balance in sompi.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BalanceView {
    pub mature: u64,
    pub pending: u64,
    pub outgoing: u64,
    pub mature_utxos: usize,
    pub pending_utxos: usize,
    pub stasis_utxos: usize,
}

/// The receive or change chain of an HD account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Chain {
    Receive,
    Change,
}

impl Chain {
    pub fn label(self) -> &'static str {
        match self {
            Chain::Receive => "receive",
            Chain::Change => "change",
        }
    }
}

/// One derived address of an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressRow {
    pub chain: Chain,
    pub index: u32,
    /// The full derivation path (`m/44'/111111'/0'/0/3`).
    pub path: String,
    pub address: String,
    /// Sompi held in the account's UTXOs on this address.
    pub balance: u64,
    pub utxos: usize,
    /// Whether it ever received anything (it holds UTXOs, or the wallet's history has
    /// it as a receiver).
    pub used: bool,
    /// The wallet's label for it.
    pub label: Option<String>,
}

/// Where a UTXO stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UtxoState {
    /// Spendable.
    Mature,
    /// Not yet past the maturity period (a fresh coinbase is in stasis first).
    Pending,
    Stasis,
    /// Spent by a transaction of ours the node hasn't confirmed yet.
    Spending,
}

impl UtxoState {
    pub fn label(self) -> &'static str {
        match self {
            UtxoState::Mature => "mature",
            UtxoState::Pending => "pending",
            UtxoState::Stasis => "stasis",
            UtxoState::Spending => "spending",
        }
    }
}

/// One unspent output of an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UtxoRow {
    pub outpoint: Outpoint,
    pub address: String,
    /// The address's place in the account (`receive 3`), when it is one of its own.
    pub chain: Option<(Chain, u32)>,
    pub amount: u64,
    pub block_daa_score: u64,
    pub is_coinbase: bool,
    pub state: UtxoState,
    /// On the account's freeze list: automatic selection never spends it.
    pub frozen: bool,
    /// The wallet's label for the output, else its address's.
    pub label: Option<String>,
}

/// A transaction output: the transaction id (hex) and the output's index.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Outpoint {
    pub txid: String,
    pub index: u32,
}

impl std::fmt::Display for Outpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.txid, self.index)
    }
}

impl std::str::FromStr for Outpoint {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let (txid, index) = s
            .rsplit_once(':')
            .ok_or_else(|| format!("`{s}` isn't an outpoint (txid:index)"))?;
        if txid.len() != 64 || !txid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("`{txid}` isn't a transaction id"));
        }
        let index = index
            .parse()
            .map_err(|_| format!("`{index}` isn't an output index"))?;
        Ok(Outpoint {
            txid: txid.to_ascii_lowercase(),
            index,
        })
    }
}

/// An account of an open wallet.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountView {
    /// The account id as hex.
    pub id: String,
    pub name: Option<String>,
    /// The SDK's account kind (`kaspa-bip32-standard`, `kaspa-bip32-watch-standard`, …).
    pub kind: String,
    /// The BIP44 account index (`m/44'/111111'/<index>'`), for HD accounts.
    pub account_index: Option<u64>,
    /// The key it derives from (none for a watch-only account).
    pub key_id: Option<String>,
    pub watch_only: bool,
    pub balance: Option<BalanceView>,
    pub receive_address: Option<String>,
    pub change_address: Option<String>,
    /// The account's extended public key(s), for watch-only use elsewhere.
    pub xpub: Vec<String>,
    pub addresses: Vec<AddressRow>,
    /// Every UTXO of the account (capped at [`MAX_UTXO_ROWS`]).
    pub utxos: Vec<UtxoRow>,
    pub utxos_truncated: bool,
    /// Receive addresses in a row, at the end of the chain, never used: past
    /// [`super::GAP_LIMIT`], a restore elsewhere misses funds sent to the last ones.
    pub receive_gap: u32,
    /// The same for the change chain. Each send moves it on by one used address, so a
    /// gap past [`super::GAP_LIMIT`] means the index was moved (the wallet file keeps it
    /// unencrypted): change sent there is out of a restore's sight.
    pub change_gap: u32,
}

impl AccountView {
    pub fn display_name(&self) -> String {
        match (&self.name, self.account_index) {
            (Some(n), _) if !n.is_empty() => n.clone(),
            (_, Some(i)) => format!("Account {i}"),
            _ => format!("Account {}", &self.id[..self.id.len().min(8)]),
        }
    }

    pub fn kind_label(&self) -> &'static str {
        kind_label(&self.kind)
    }

    pub fn is_hd(&self) -> bool {
        self.account_index.is_some()
    }
}

/// A short name for an SDK account kind.
pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "kaspa-bip32-standard" => "HD (BIP44)",
        "kaspa-bip32-watch-standard" => "HD watch-only",
        "kaspa-legacy-standard" => "legacy",
        "kaspa-multisig-standard" => "multisig",
        "kaspa-keypair-standard" => "keypair",
        _ => "other",
    }
}

/// The most UTXO rows kept per account.
pub const MAX_UTXO_ROWS: usize = 5_000;

/// Where the wallet's UTXO tracking stands with its node.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SyncView {
    /// No node to talk to.
    #[default]
    Offline,
    Connecting,
    /// Connected, waiting for the node to sync.
    NodeSyncing,
    Synced,
    /// The node has no UTXO index (`--utxoindex`): the wallet can't track funds there.
    NoUtxoIndex,
    Error(String),
}

impl SyncView {
    pub fn label(&self) -> String {
        match self {
            SyncView::Offline => "offline".into(),
            SyncView::Connecting => "connecting".into(),
            SyncView::NodeSyncing => "node syncing".into(),
            SyncView::Synced => "synced".into(),
            SyncView::NoUtxoIndex => "node has no UTXO index".into(),
            SyncView::Error(e) => format!("error: {e}"),
        }
    }
}

/// An open wallet.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenWalletView {
    pub file: WalletFile,
    pub network: String,
    pub keys: Vec<KeyView>,
    pub accounts: Vec<AccountView>,
    pub sync: SyncView,
    /// The node's DAA score as the wallet last saw it.
    pub daa_score: Option<u64>,
    /// The user's labels (`<file>.meta.toml`).
    pub labels: super::meta::WalletLabels,
}

impl OpenWalletView {
    pub fn account(&self, id: &str) -> Option<&AccountView> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn total(&self) -> BalanceView {
        let mut t = BalanceView::default();
        for b in self.accounts.iter().filter_map(|a| a.balance) {
            t.mature += b.mature;
            t.pending += b.pending;
            t.outgoing += b.outgoing;
            t.mature_utxos += b.mature_utxos;
            t.pending_utxos += b.pending_utxos;
            t.stasis_utxos += b.stasis_utxos;
        }
        t
    }
}

/// The kind of a wallet history record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryKind {
    Incoming,
    Outgoing,
    Batch,
    Change,
    External,
    Reorg,
    Stasis,
    TransferIn,
    TransferOut,
}

impl HistoryKind {
    pub fn label(self) -> &'static str {
        match self {
            HistoryKind::Incoming => "incoming",
            HistoryKind::Outgoing => "outgoing",
            HistoryKind::Batch => "batch",
            HistoryKind::Change => "change",
            HistoryKind::External => "external",
            HistoryKind::Reorg => "reorg",
            HistoryKind::Stasis => "stasis",
            HistoryKind::TransferIn => "transfer in",
            HistoryKind::TransferOut => "transfer out",
        }
    }

    pub fn is_incoming(self) -> bool {
        matches!(
            self,
            HistoryKind::Incoming | HistoryKind::External | HistoryKind::TransferIn
        )
    }
}

/// A transaction of an account, as the wallet recorded it.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryRow {
    pub txid: String,
    pub kind: HistoryKind,
    /// What it moved, in sompi (received, or sent without the change).
    pub value: u64,
    pub fees: Option<u64>,
    pub block_daa_score: u64,
    pub time_ms: Option<u64>,
    /// Where the funds arrived (incoming, and a transfer from another account: this
    /// account's UTXOs) or the transaction's output addresses (outgoing: the destinations
    /// and the change). Each once.
    pub addresses: Vec<String>,
    /// Not mature yet by the node's DAA score (unknown without one: false). Maturity is
    /// counted from the block the wallet stamped the record with, so for an outgoing
    /// transaction this says nothing about whether the node accepted it: only the
    /// mempool does (`WalletRegistry::speed_up`).
    pub pending: bool,
    /// The wallet's label for the transaction.
    pub label: Option<String>,
}

/// A page of an account's history.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryPage {
    pub rows: Vec<HistoryRow>,
    /// Records the wallet holds for the account in all.
    pub total: u64,
    pub loading: bool,
    pub error: Option<String>,
}

/// What a draft send would do: the SDK's generator run without signing.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SendPreview {
    /// The amount the destination gets (for a "Max" send, everything minus the fees).
    pub amount: u64,
    pub fees: u64,
    pub mass: u64,
    pub transactions: usize,
    /// The UTXOs consumed, all transactions together.
    pub utxos: usize,
    /// The amount the selected UTXOs hold (for coin control).
    pub selected_total: Option<u64>,
    /// The account's UTXOs the send spends, in the order the generator took them: the
    /// send signs these and no others.
    pub inputs: Vec<Outpoint>,
    /// The final transaction's outputs but the change (address, sompi): what the send
    /// pays, compared again before signing.
    pub payments: Vec<(String, u64)>,
    /// The draft this previews (set by `estimate`): a send signs only this draft.
    pub draft: Option<super::service::SendDraft>,
    /// What deserves a second look before signing.
    pub warnings: Vec<SendWarning>,
    /// What the send reveals about the wallet.
    pub privacy: Option<super::privacy::PrivacyReport>,
}

/// A send's share of the account's spendable balance from which it is called large.
pub const LARGE_SHARE_PERCENT: u64 = 50;
/// Fees from this share of the amount sent on are called high (in tenths of a percent).
pub const HIGH_FEE_PERMILLE: u64 = 50;

/// Something about a send to check before signing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendWarning {
    /// The destination is an address of this wallet (`account` names the account, and
    /// `same_account` says it is the one sending).
    OwnAddress {
        address: String,
        account: String,
        same_account: bool,
    },
    /// The wallet never sent to this address before.
    NewAddress { address: String },
    /// The send (with its fees) takes this share of the account's spendable balance.
    LargeShare { percent: u64 },
    /// The fees are this many tenths of a percent of the amount.
    HighFee { permille: u64 },
    /// The change goes this many addresses past the last used one of the change chain.
    ChangeGap { gap: u32 },
}

impl SendWarning {
    pub fn text(&self) -> String {
        match self {
            SendWarning::OwnAddress {
                account,
                same_account: true,
                ..
            } => format!("The destination is an address of this account ({account}): the funds stay in it"),
            SendWarning::OwnAddress { account, .. } => {
                format!("The destination is an address of this wallet ({account})")
            }
            SendWarning::NewAddress { .. } => {
                "This wallet never sent to this address: compare it with where you got it, group by group".into()
            }
            SendWarning::LargeShare { percent } => {
                format!("This send takes {percent}% of the account's spendable balance")
            }
            SendWarning::HighFee { permille } => format!(
                "The fees are {}.{}% of the amount sent",
                permille / 10,
                permille % 10
            ),
            SendWarning::ChangeGap { gap } => format!(
                "The change goes {gap} addresses past the last used change address: a restore \
                 from the recovery words may not find it. The wallet file's address index may \
                 have been changed; rescan the account (Deep scan) before sending"
            ),
        }
    }
}

impl SendPreview {
    /// More than one transaction: the inputs are first compounded.
    pub fn is_batch(&self) -> bool {
        self.transactions > 1
    }
}

/// The send in progress or last finished, per account of an open wallet.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum SendStatus {
    #[default]
    Idle,
    Estimating,
    Estimated(Box<SendPreview>),
    EstimateFailed(String),
    Sending {
        submitted: usize,
    },
    Sent {
        txids: Vec<String>,
        fees: u64,
        amount: u64,
    },
    Failed(String),
    /// A batch stopped partway: `txids` were accepted (moving funds within the account),
    /// the rest not.
    PartlySent {
        txids: Vec<String>,
        error: String,
    },
}

/// A wallet event worth telling the user (a toast).
#[derive(Debug, Clone, PartialEq)]
pub struct WalletNotice {
    pub seq: u64,
    pub level: NoticeLevel,
    pub wallet: String,
    pub account: Option<String>,
    pub text: String,
    pub txid: Option<String>,
    /// The request this notice answers (`WalletCommand::Tagged`), so a dialog waiting
    /// for its own request never takes another's "done" or failure for it.
    pub request: Option<u64>,
}

impl WalletNotice {
    /// A notice on no transaction in particular.
    pub fn new(level: NoticeLevel, text: impl Into<String>) -> Self {
        Self {
            seq: 0,
            level,
            wallet: String::new(),
            account: None,
            text: text.into(),
            txid: None,
            request: None,
        }
    }
}

/// What a [`WalletNotice`] tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// Funds moved, or the wallets locked.
    Activity,
    /// A request finished ("Created the account").
    Done,
    /// A request failed.
    Failed,
}

/// Fee levels from the node's estimate.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FeeRates {
    pub low: f64,
    pub normal: f64,
    pub priority: f64,
    /// The node's estimated inclusion time at each rate, in seconds; `None` for a level
    /// the node gave no bucket for (its rate then falls back to the next cheaper one).
    pub low_seconds: Option<f64>,
    pub normal_seconds: Option<f64>,
    pub priority_seconds: Option<f64>,
}

/// The `WalletsState::busy` key of an operation on no wallet in particular.
pub const NO_FILE: &str = "";

/// Run `operation` with `what` shown as the wallet's operation in progress
/// (`WalletsState::busy`, under `file` or [`NO_FILE`]), cleared when it ends.
pub(crate) async fn while_busy<T>(
    app: &tokio::sync::RwLock<crate::app::App>,
    file: &str,
    what: &str,
    operation: impl std::future::Future<Output = T>,
) -> T {
    set_busy(app, file, Some(what)).await;
    let result = operation.await;
    set_busy(app, file, None).await;
    result
}

async fn set_busy(app: &tokio::sync::RwLock<crate::app::App>, file: &str, what: Option<&str>) {
    let mut app = app.write().await;
    match what {
        Some(w) => app.wallets.busy.insert(file.to_string(), w.to_string()),
        None => app.wallets.busy.remove(file),
    };
    app.mark_dirty();
}

/// Everything the frontends show of the wallets (`App.wallets`).
#[derive(Debug, Clone, Default)]
pub struct WalletsState {
    /// The wallet files in the wallets folder.
    pub files: Vec<WalletFile>,
    /// Open wallets by file name.
    pub open: BTreeMap<String, OpenWalletView>,
    /// The wallet the Wallet tab shows.
    pub selected: Option<String>,
    /// The account the Wallet tab shows, per wallet.
    pub selected_account: BTreeMap<String, String>,
    /// An operation in progress (opening, creating, scanning…), by wallet file ("" for
    /// none in particular).
    pub busy: BTreeMap<String, String>,
    /// The send per wallet.
    /// The send in progress or last finished, by (wallet file, account id): one
    /// account's never shows on another.
    pub send: BTreeMap<(String, String), SendStatus>,
    /// History pages by (wallet, account).
    pub history: BTreeMap<(String, String), HistoryPage>,
    /// A mnemonic generated for the create wizard: shown once, then cleared.
    pub generated_mnemonic: Option<GeneratedMnemonic>,
    /// The highest account index a discovery found used, for the import wizard.
    pub discovery: Option<DiscoveryResult>,
    pub fee_rates: Option<FeeRates>,
    /// Events to toast (activity, and requests that finished or failed); the GUI shows
    /// those past the last `seq` it saw.
    pub notices: Vec<WalletNotice>,
    pub notice_seq: u64,
    /// Why the wallets folder couldn't be used, if so.
    pub storage_error: Option<String>,
    /// A key's recovery secret asked for to back it up: shown, then cleared.
    pub revealed: Option<RevealedSecret>,
    /// Why a recovery secret couldn't be shown, by the request that asked.
    pub reveal_error: Option<(u64, String)>,
    /// When open wallets lock by themselves (`~/.x4kas/wallet.toml`).
    pub settings: super::WalletSettings,
    /// Why the settings couldn't be loaded or saved, if so.
    pub settings_error: Option<String>,
    /// Bumped by the GUI on every frame with user input: the auto-lock task reads it.
    pub input_seq: u64,
    /// Bumped by the auto-lock task each time it locks: the GUI then drops typed
    /// passwords and shown phrases, and hides the wallets being closed.
    pub lock_seq: u64,
    /// The last PSKB made, signed, read or broadcast.
    pub pskb: Option<PskbOutcome>,
    /// The last message signed.
    pub signed_message: Option<SignedMessage>,
    /// The transaction being sped up (replaced with a higher fee), and how it went.
    pub speed_up: Option<SpeedUpState>,
}

/// A replacement in the works: its fees worked out, then submitted.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SpeedUpState {
    pub file: String,
    pub txid: String,
    pub fee_rate: f64,
    pub busy: bool,
    /// The replacement worked out for `fee_rate`: what the user reviews and signs.
    pub quote: Option<SpeedUpQuote>,
    /// The replacement's id, once submitted.
    pub replaced_by: Option<String>,
    pub error: Option<String>,
}

/// A replacement worked out: the original's fees, the replacement's, and the payments
/// it keeps (address, sompi), all from the wallet's own record of the transaction.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpeedUpQuote {
    pub old_fees: u64,
    pub new_fees: u64,
    pub payments: Vec<(String, u64)>,
}

/// A PSKB request's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct PskbOutcome {
    pub request: u64,
    pub result: Result<PskbDone, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PskbDone {
    /// A bundle (made, signed or read) in its text form, with what it does.
    Bundle {
        text: String,
        summary: super::pskb::PskbSummary,
    },
    /// The transactions submitted, in order; `error` says why the rest weren't.
    Broadcast {
        txids: Vec<String>,
        error: Option<String>,
    },
}

/// A signed message's answer: the signature (hex) or why not.
#[derive(Debug, Clone, PartialEq)]
pub struct SignedMessage {
    pub request: u64,
    pub address: String,
    pub result: Result<String, String>,
}

/// A key's recovery secret, decrypted for the user to write down. Its `Drop` zeroizes it.
#[derive(Clone, PartialEq, Eq)]
pub struct RevealedSecret {
    pub request: u64,
    pub key_id: String,
    /// What it is: "mnemonic", "BIP39 seed", "extended private key" or "private key".
    pub kind: &'static str,
    /// The words (or the key) to write down.
    pub text: String,
}

impl RevealedSecret {
    /// A mnemonic, whose words can be asked back.
    pub fn is_mnemonic(&self) -> bool {
        self.kind == "mnemonic"
    }
}

impl std::fmt::Debug for RevealedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RevealedSecret")
            .field("request", &self.request)
            .field("kind", &self.kind)
            .field("text", &"<redacted>")
            .finish()
    }
}

impl Drop for RevealedSecret {
    fn drop(&mut self) {
        zeroize_string(&mut self.text);
    }
}

/// A fresh mnemonic for the create wizard. Its `Drop` zeroizes the phrase.
#[derive(Clone, PartialEq, Eq)]
pub struct GeneratedMnemonic {
    pub request: u64,
    pub phrase: String,
}

impl std::fmt::Debug for GeneratedMnemonic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeneratedMnemonic")
            .field("request", &self.request)
            .field("phrase", &"<redacted>")
            .finish()
    }
}

impl Drop for GeneratedMnemonic {
    fn drop(&mut self) {
        zeroize_string(&mut self.phrase);
    }
}

/// What an account discovery found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryResult {
    pub request: u64,
    /// The last account index with activity, if any.
    pub last_account_index: Option<u64>,
    /// What was searched (`Discovery::searched`), once done.
    pub searched: Option<String>,
    pub error: Option<String>,
}

impl WalletsState {
    pub fn selected_wallet(&self) -> Option<&OpenWalletView> {
        self.selected.as_ref().and_then(|f| self.open.get(f))
    }

    pub fn selected_account_of(&self, file: &str) -> Option<&AccountView> {
        let wallet = self.open.get(file)?;
        match self.selected_account.get(file) {
            Some(id) => wallet.account(id).or(wallet.accounts.first()),
            None => wallet.accounts.first(),
        }
    }

    pub fn push_notice(&mut self, mut notice: WalletNotice) {
        self.notice_seq += 1;
        notice.seq = self.notice_seq;
        self.notices.push(notice);
        if self.notices.len() > 100 {
            self.notices.remove(0);
        }
    }

    /// The keys of an open wallet not yet backed up.
    pub fn not_backed_up(&self, file: &str) -> Vec<&KeyView> {
        self.open
            .get(file)
            .map(|w| w.keys.iter().filter(|k| !k.backed_up).collect())
            .unwrap_or_default()
    }

    /// Forget everything about a closed wallet.
    pub fn forget(&mut self, file: &str) {
        self.open.remove(file);
        self.busy.remove(file);
        self.send.retain(|(f, _), _| f != file);
        self.history.retain(|(f, _), _| f != file);
        if self.selected.as_deref() == Some(file) {
            self.selected = self.open.keys().next().cloned();
        }
    }
}

/// Overwrite a string's bytes before it is freed.
pub fn zeroize_string(s: &mut String) {
    // SAFETY: zero bytes are valid UTF-8.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    s.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outpoint_round_trips() {
        let txid = "ab".repeat(32);
        let o: Outpoint = format!("{txid}:3").parse().unwrap();
        assert_eq!(o.index, 3);
        assert_eq!(o.to_string(), format!("{txid}:3"));
        assert!("abc:1".parse::<Outpoint>().is_err());
        assert!(format!("{txid}:x").parse::<Outpoint>().is_err());
        assert!(txid.parse::<Outpoint>().is_err());
    }

    #[test]
    fn generated_mnemonic_is_redacted() {
        let m = GeneratedMnemonic {
            request: 1,
            phrase: "abandon ability able".into(),
        };
        assert!(!format!("{m:?}").contains("abandon"));
    }

    #[test]
    fn revealed_secret_is_redacted() {
        let r = RevealedSecret {
            request: 1,
            key_id: "k".into(),
            kind: "mnemonic",
            text: "abandon ability able".into(),
        };
        assert!(!format!("{r:?}").contains("abandon"));
        assert!(r.is_mnemonic());
    }

    #[test]
    fn warning_texts() {
        assert_eq!(
            SendWarning::HighFee { permille: 125 }.text(),
            "The fees are 12.5% of the amount sent"
        );
        assert!(
            SendWarning::LargeShare { percent: 80 }
                .text()
                .contains("80%")
        );
    }

    #[test]
    fn zeroize_clears() {
        let mut s = String::from("secret words");
        zeroize_string(&mut s);
        assert!(s.is_empty());
    }
}
