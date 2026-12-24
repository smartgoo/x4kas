//! Wallet tab: HD wallets on rusty-kaspa's wallet SDK. A sidebar lists the wallet files
//! (several may be open at once) with each open wallet's keys and accounts. The page
//! shows one of two scopes (`Scope`): the wallet row picks the wallet as a whole, with
//! the views Overview (its balance, each account's holdings, the newest activity),
//! History and UTXOs (every account's, merged) and Keys (backup state, the wallet
//! file's name, password and labels); an account row picks that account, with the
//! views Overview (the balance, the receive address, recent activity), Send (outputs,
//! fee level, a live preview, a confirmation with the password; coin control and the
//! payload under Advanced), Receive (the address with its QR code, a payment request,
//! earlier addresses), History, Addresses (receive and change chains) and UTXOs
//! (select, freeze, spend), and under Tools ▾ Account details (path, xpub, rescan),
//! Sign message and Offline signing (PSKB). Keys are backed up (the words shown
//! again, three asked back) from the sidebar or the Keys view; open wallets lock themselves after a time
//! without input or a sleep (`auto_lock`). A dialog that sends a request stays open
//! until the request's notice answers it (`DialogWait`), showing a failure in place.
//! Every request goes to the controller as a `UiCommand::Wallet`; passwords and
//! mnemonics live only in this tab's dialogs and are zeroized when a dialog closes.

use std::collections::{BTreeMap, BTreeSet};

use eframe::egui::{self, Button, RichText, TextEdit, Ui};
use egui_extras::Column;

use super::theme;
use super::widgets::{
    CARD_GAP, address, address_bare, card, card_overhead, card_with_header, copy_value_of,
    danger_button, kv, kv_grid, kv_with, modal_window, page_table, placeholder, primary_button,
    table_header, table_row_height, table_rows, transaction_id, weighted_columns,
};
use x4kas_core::app::{ActiveConnection, App};
use x4kas_core::controller::{CommandSender, UiCommand};
use x4kas_core::format::{
    address_prefix, format_kas_exact, format_number, format_usd_exact, format_utc, is_mainnet,
    kas_unit, parse_kas_to_sompi, shorten_middle, sompi_to_usd,
};
use x4kas_core::wallet::{
    AccountView, AmountUnit, Chain, CoinControl, CreateWallet, GAP_LIMIT, HistoryKind, HistoryPage,
    HistoryRow, KeyView, LabelKind, MAX_FEE_RATE, MIN_PASSWORD_CHARS, NoticeLevel, OpenWalletView,
    Outpoint, PaymentUri, PrivacyReport, PskbDone, PskbSummary, QrMatrix, Secret, SendDraft,
    SendPreview, SendStatus, SendTarget, SendWarning, SyncView, UtxoRow, UtxoState, WalletCommand,
    address_groups, parse_send_amount, password_problem, zeroize_string,
};
use x4kas_core::watch::validate_address;

/// The banner over the whole Wallet tab.
const EXPERIMENTAL: &str = "⚠ EXPERIMENTAL: x4kas is experimental software and its wallet has not been audited. Do NOT use it for mainnet funds. Use testnet wallets only.";

const SIDEBAR_WIDTH: f32 = 300.0;
/// Why the public resolver is a privacy risk for a wallet.
const RESOLVER_PRIVACY: &str = "Connected through the public resolver: a public node someone else \
     runs sees every address of your open wallets and can link them to each other and to your IP \
     address. Connect to your own node (started with --utxoindex) for privacy.";
/// Why an unencrypted connection to another machine is a risk for a wallet.
const UNENCRYPTED_NODE: &str = "Connected to a node on another machine without encryption \
     (ws://): anyone on the network path sees your wallets' addresses and can answer in the \
     node's place, showing false balances and history. Use wss:// or a node on this machine.";
/// The side of the Receive view's QR code, in points.
const QR_SIZE: f32 = 208.0;
/// Rows of the Overview's recent activity.
const RECENT_ROWS: usize = 5;
/// Rows of the wallet Overview's recent activity across accounts.
const WALLET_ACTIVITY_ROWS: usize = 10;
/// The balance figure's font size on the Overview.
const HERO_FONT: f32 = theme::FONT_SIZE * 2.2;
/// How many characters of a sync error the chip shows (the whole on hover).
const SYNC_ERROR_CHARS: usize = 40;
const HISTORY_PAGE: u64 = 50;
/// How long the send form waits after an edit before asking for a new estimate.
const ESTIMATE_DEBOUNCE: f64 = 0.4;
/// How often the fee estimate is asked for while Send is on show.
const FEE_RATES_EVERY: f64 = 30.0;

/// A text field's contents that are a secret: zeroized when dropped or cleared.
#[derive(Default)]
struct Pw(String);

impl Pw {
    fn take(&mut self) -> Secret {
        let s = Secret::from(self.0.as_str());
        zeroize_string(&mut self.0);
        s
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for Pw {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

fn password_field(ui: &mut Ui, pw: &mut Pw, hint: &str) -> egui::Response {
    secret_field(
        ui,
        TextEdit::singleline(&mut pw.0)
            .password(true)
            .hint_text(hint)
            .desired_width(260.0),
    )
}

/// A text field holding a secret. egui's undo history keeps copies of what was typed,
/// even in password mode (and Ctrl+Z would bring a password back once taken): it is
/// dropped after every frame.
fn secret_field(ui: &mut Ui, edit: TextEdit<'_>) -> egui::Response {
    let r = ui.add(edit);
    if let Some(mut state) = egui::text_edit::TextEditState::load(ui.ctx(), r.id) {
        state.clear_undoer();
        state.store(ui.ctx(), r.id);
    }
    r
}

/// An amount as the wallet shows it: exact decimals, thousands separators, no unit.
fn kas(sompi: u64) -> String {
    format_kas_exact(sompi)
}

/// The network the Wallet tab's amounts and addresses are of: the open wallets' own
/// (they all share one: a target on another network closes them), which holds while
/// the app is disconnected or the node's info hasn't arrived, when
/// `App::network_name` falls back to mainnet.
fn wallet_network(app: &App) -> String {
    app.wallets
        .open
        .values()
        .next()
        .map(|w| w.network.clone())
        .unwrap_or_else(|| app.network_name())
}

/// The coin's unit on the wallets' network: `KAS`, or `TKAS` on a testnet.
fn unit(app: &App) -> &'static str {
    kas_unit(&wallet_network(app))
}

/// An amount with its unit: `1,234.5 TKAS`.
fn kas_u(app: &App, sompi: u64) -> String {
    format!("{} {}", kas(sompi), unit(app))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum View {
    #[default]
    Overview,
    Send,
    Receive,
    History,
    Addresses,
    Utxos,
    /// Tools: the account's path, keys and scans.
    Details,
    Message,
    Offline,
}

impl View {
    /// The tab strip, by how often each is used.
    const MAIN: [View; 6] = [
        View::Overview,
        View::Send,
        View::Receive,
        View::History,
        View::Addresses,
        View::Utxos,
    ];
    /// The Tools ▾ menu.
    const TOOLS: [View; 3] = [View::Details, View::Message, View::Offline];
    fn label(self) -> &'static str {
        match self {
            View::Overview => "Overview",
            View::Send => "Send",
            View::Receive => "Receive",
            View::History => "History",
            View::Addresses => "Addresses",
            View::Utxos => "UTXOs",
            View::Details => "Account details",
            View::Message => "Sign message",
            View::Offline => "Offline signing",
        }
    }
    fn is_tool(self) -> bool {
        View::TOOLS.contains(&self)
    }
}

/// The views of the whole wallet (`Scope::Wallet`): every account together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum WalletView {
    /// The wallet's balance, each account's holdings and the newest activity.
    #[default]
    Overview,
    /// Every account's history, merged.
    History,
    /// Every account's UTXOs.
    Utxos,
    /// The keys with their backup state, and the wallet file itself.
    Keys,
}

impl WalletView {
    const ALL: [WalletView; 4] = [
        WalletView::Overview,
        WalletView::History,
        WalletView::Utxos,
        WalletView::Keys,
    ];
    fn label(self) -> &'static str {
        match self {
            WalletView::Overview => "Overview",
            WalletView::History => "History",
            WalletView::Utxos => "UTXOs",
            WalletView::Keys => "Keys",
        }
    }
}

/// What the page shows of the selected wallet: the wallet as a whole, or the account
/// picked in the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Wallet,
    Account,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ChainFilter {
    #[default]
    All,
    Receive,
    Change,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum UtxoSort {
    #[default]
    Newest,
    Oldest,
    Largest,
    Smallest,
}

impl UtxoSort {
    const ALL: [UtxoSort; 4] = [
        UtxoSort::Newest,
        UtxoSort::Oldest,
        UtxoSort::Largest,
        UtxoSort::Smallest,
    ];
    fn label(self) -> &'static str {
        match self {
            UtxoSort::Newest => "Newest first",
            UtxoSort::Oldest => "Oldest first",
            UtxoSort::Largest => "Largest first",
            UtxoSort::Smallest => "Smallest first",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum FeeChoice {
    Low,
    #[default]
    Normal,
    Priority,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CoinMode {
    #[default]
    Auto,
    Exactly,
    Prefer,
}

/// The send form, per tab (it follows the account on show).
#[derive(Default)]
struct SendForm {
    outputs: Vec<(String, String)>,
    max: bool,
    consolidate: bool,
    fee: FeeChoice,
    custom_rate: String,
    priority_fee: String,
    payload: String,
    coins: CoinMode,
    /// The amounts are typed in USD (converted at the market price).
    usd: bool,
    /// What a pasted payment link said besides the address and amount, per output.
    link_notes: BTreeMap<usize, String>,
    /// Open (or close) the Advanced fold on the next frame: set by the UTXOs view when it
    /// starts a send with coin control, so the inputs it picked are in sight.
    open_advanced: Option<bool>,
    /// The draft last sent for an estimate, and for which wallet.
    estimated: Option<(String, SendDraft)>,
    /// The form (`form_key`) as it was when that estimate was asked for.
    estimated_form: String,
    /// When the form last changed (egui time).
    changed_at: f64,
}

enum Dialog {
    Open {
        file: String,
        password: Pw,
    },
    Create(Box<CreateWizard>),
    ImportFile {
        path: String,
    },
    AddKey {
        mnemonic: Pw,
        use_passphrase: bool,
        passphrase: Pw,
        password: Pw,
        accounts: String,
    },
    NewAccount {
        key_id: String,
        needs_passphrase: bool,
        name: String,
        /// The BIP44 index it will get: the one after the key's highest.
        index: u64,
        password: Pw,
        passphrase: Pw,
    },
    /// Look for a key's used accounts and create the ones the wallet lacks.
    FindAccounts {
        key_id: String,
        needs_passphrase: bool,
        password: Pw,
        passphrase: Pw,
    },
    ImportXpub {
        name: String,
        xpub: String,
        password: Pw,
    },
    RenameAccount {
        account: String,
        name: String,
        password: Pw,
    },
    RenameWallet {
        title: String,
        password: Pw,
    },
    ChangePassword {
        old: Pw,
        new: Pw,
        again: Pw,
    },
    Delete {
        file: String,
        /// The wallet's name typed back to confirm.
        typed: String,
    },
    /// Edit a wallet label (address, transaction or output).
    Label {
        kind: LabelKind,
        key: String,
        text: String,
    },
    ImportLabels {
        path: String,
    },
    /// Replace an outgoing transaction still in the mempool with a higher fee.
    SpeedUp {
        account: String,
        txid: String,
        rate: String,
        password: Pw,
        passphrase: Pw,
        needs_passphrase: bool,
        /// The rate last estimated.
        estimated: Option<f64>,
    },
    /// Show a key's recovery secret (after its password), then ask words back.
    Backup(Box<BackupDialog>),
    /// Sign or broadcast a PSKB whose summary is on show: what is confirmed is what goes.
    PskbConfirm {
        file: String,
        account: String,
        action: PskbAction,
        text: String,
        summary: Box<PskbSummary>,
        password: Pw,
        passphrase: Pw,
        needs_passphrase: bool,
    },
    /// The draft and the preview reviewed: what is signed is what was shown.
    ConfirmSend {
        /// The wallet it sends from, fixed when it opened.
        file: String,
        draft: SendDraft,
        preview: Box<SendPreview>,
        password: Pw,
        passphrase: Pw,
        needs_passphrase: bool,
        /// The KAS price the amounts were typed in USD at, when they were.
        usd_rate: Option<f64>,
        /// "Sign and send" was clicked: the dialog waits for the send's outcome, closing
        /// once it went out and showing a failure (a wrong password) in place.
        submitted: bool,
        /// The fee level picked on the form, by name (the rates of two levels can be
        /// the same, so the rate alone doesn't say).
        fee_level: &'static str,
    },
}

/// A dialog's request in flight: its tag (`WalletCommand::Tagged`, answered by the
/// notice carrying it, so the dialog closes on its own "done" and shows its own failure
/// in place, never another request's) and the wallet it names (empty for one on no
/// wallet in particular), for the operation in progress shown meanwhile.
struct DialogWait {
    request: u64,
    wallet: String,
}

/// What a dialog's footer row was clicked for.
#[derive(PartialEq, Eq)]
enum Footer {
    Submit,
    Cancel,
    Nothing,
}

/// Where the send form fails to read: per output, or in general (fees, inputs).
#[derive(Default)]
struct FormErrors {
    outputs: BTreeMap<usize, String>,
    general: Vec<String>,
}

impl Dialog {
    /// Whether it acts on the wallet (and account) on show, rather than on one it holds.
    fn follows_selection(&self) -> bool {
        !matches!(
            self,
            Dialog::Open { .. }
                | Dialog::Create(_)
                | Dialog::ImportFile { .. }
                | Dialog::Delete { .. }
                | Dialog::ConfirmSend { .. }
                | Dialog::PskbConfirm { .. }
        )
    }
}

/// The backup dialog: the password first, then the secret on show, then (for a
/// mnemonic) three of its words asked back.
#[derive(Default)]
struct BackupDialog {
    key_id: String,
    key_name: String,
    needs_passphrase: bool,
    password: Pw,
    passphrase: Pw,
    /// The reveal asked for, until its answer (or an error) arrives.
    waiting: Option<u64>,
    error: Option<String>,
    /// What the secret is ("mnemonic", …) and the secret, once revealed.
    shown: Option<(&'static str, Pw)>,
    /// The words asked back: (position, typed); empty until asked.
    verify: Vec<(usize, String)>,
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum CreateStep {
    /// New, restored or an imported file.
    #[default]
    Kind,
    Name,
    Mnemonic,
    Verify,
    Secure,
}

#[derive(Default)]
struct CreateWizard {
    step: CreateStep,
    title: String,
    import: bool,
    words: u8,
    /// The phrase: generated (shown once) or typed.
    mnemonic: Pw,
    request: u64,
    /// The words asked back: (position, typed).
    verify: Vec<(usize, String)>,
    use_passphrase: bool,
    passphrase: Pw,
    passphrase_again: Pw,
    password: Pw,
    password_again: Pw,
    accounts: String,
    discovery_request: Option<u64>,
    error: Option<String>,
    /// The words weren't asked back ("Back up later"): the wallet starts not backed up.
    skipped_verify: bool,
    /// "Import a wallet file" was picked: the caller swaps in that dialog.
    import_file: bool,
}

#[derive(Default)]
pub struct WalletTab {
    /// The account view on show.
    view: View,
    /// The wallet view on show.
    wallet_view: WalletView,
    /// The scope on show per wallet: the wallet row or an account row in the sidebar.
    /// A wallet without an entry shows itself when it has several accounts, else its
    /// one account.
    scope: BTreeMap<String, Scope>,
    /// The account selected per wallet as the page last saw it: a change (a sidebar
    /// click, an account just created) shows that account.
    account_seen: BTreeMap<String, String>,
    chain_filter: ChainFilter,
    funded_only: bool,
    rescan_depth: String,
    /// Selected UTXOs per (wallet, account).
    selection: BTreeMap<(String, String), BTreeSet<Outpoint>>,
    send: SendForm,
    /// The (wallet, account) the send form was filled for: another on show resets it.
    send_for: Option<(String, String)>,
    dialog: Option<Dialog>,
    /// The open dialog's request, until its notice answers it.
    dialog_wait: Option<DialogWait>,
    /// The open dialog's last request's failure, shown in it.
    dialog_error: Option<String>,
    /// The open dialog hasn't focused its first field yet.
    dialog_focus: bool,
    /// Egui time the fee rates were last asked for.
    fee_rates_at: Option<f64>,
    /// The estimate last asked for, counted over the tab's life (never reset with the
    /// form: the controller drops an estimate older than the newest it has seen for the
    /// wallet, so a counter starting over would have every new form's estimates dropped).
    estimate_generation: u64,
    /// History pages asked for, so a page isn't asked twice.
    history_asked: BTreeSet<(String, String)>,
    /// Each wallet's sync state as the history last saw it: when it moves, pages that
    /// failed are asked again (one asked while the SDK reloads the accounts on a
    /// connect finds no account).
    history_sync: BTreeMap<String, SyncView>,
    files_asked: bool,
    request_seq: u64,
    /// `WalletsState::notice_seq` when the history was last asked for: new activity
    /// asks again.
    history_seq: u64,
    /// The idle and sleep clock that locks the open wallets, with its monotonic base.
    /// The last `WalletsState::lock_seq` acted on.
    lock_seen: u64,
    /// Wallets auto-lock closed, hidden until they report closed.
    locking: BTreeSet<String>,
    /// The receive address the receive card shows, by (wallet, account): one already
    /// derived, by index. None: the newest.
    receive_index: BTreeMap<(String, String), u32>,
    /// The receive card's payment request: an amount (KAS) and a message.
    request_amount: String,
    request_message: String,
    /// The QR code on show, by the text it encodes.
    qr: Option<(String, Result<QrMatrix, String>)>,
    /// The public resolver's privacy note was dismissed (for this run).
    privacy_dismissed: bool,
    /// The UTXO list's filter (address, outpoint or label text), state and order.
    utxo_filter: String,
    utxo_state: Option<UtxoState>,
    utxo_sort: UtxoSort,
    /// The Sign message view.
    message: MessageForm,
    /// The Offline (PSKB) view.
    offline: OfflineForm,
    /// The wallet and account on show when the open dialog first drew.
    dialog_scope: Option<(Option<String>, Option<String>)>,
    /// The account the Sign message view's address was filled for.
    message_account: String,
    /// The History view's text filter, and whether it shows change and batch records.
    history_filter: String,
    history_all: bool,
    /// Account details shows the extended public key.
    show_xpub: bool,
}

#[derive(Default)]
struct MessageForm {
    address: String,
    text: String,
    password: Pw,
    passphrase: Pw,
    request: Option<u64>,
    verify_address: String,
    verify_text: String,
    verify_signature: String,
}

#[derive(Default)]
struct OfflineForm {
    /// The PSKB pasted in (or made here).
    text: String,
    /// The request whose answer the view shows, and the account it was for.
    request: Option<u64>,
    request_account: String,
    /// The last bundle read (made or signed) here: its text, the account it was read
    /// for and what it does. Signing and broadcasting take only this text, confirmed.
    reviewed: Option<(String, String, PskbSummary)>,
}

impl OfflineForm {
    /// The summary of the text in the field, read for `account`, if it was.
    fn summary_for(&self, account: &str) -> Option<&PskbSummary> {
        self.reviewed
            .as_ref()
            .filter(|(text, acc, _)| text == self.text.trim() && acc == account)
            .map(|(_, _, s)| s)
    }
}

/// What a history table shows: the rows with their accounts, and what frames them.
#[derive(Default)]
struct HistoryRows<'a> {
    rows: Vec<(&'a AccountView, &'a HistoryRow)>,
    /// The shown accounts' addresses: an outgoing row's "paid to" is its first output
    /// that isn't one of them.
    own: BTreeSet<&'a str>,
    /// Change and consolidation records, hidden unless "Show all records".
    hidden: usize,
    /// Records the wallet holds for the accounts in all.
    total: u64,
    loading: bool,
    errors: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PskbAction {
    Sign,
    Broadcast,
}

fn send(cmd_tx: &CommandSender, cmd: WalletCommand) {
    let _ = cmd_tx.send(UiCommand::Wallet(Box::new(cmd)));
}

/// Enter pressed in one of a dialog's fields (egui takes the focus from a single-line
/// field on Enter, so the press shows as the field losing focus).
fn enter_on(ui: &Ui, fields: &[&egui::Response]) -> bool {
    fields.iter().any(|r| r.lost_focus()) && ui.input(|i| i.key_pressed(egui::Key::Enter))
}

impl WalletTab {
    pub fn modal_open(&self) -> bool {
        self.dialog.is_some()
    }

    fn next_request(&mut self) -> u64 {
        self.request_seq += 1;
        self.request_seq
    }

    /// Auto-lock's GUI half, called every frame whatever the tab: count the user's input
    /// for the controller's auto-lock task (which decides, frames or not), and when it
    /// locked, drop typed passwords and shown phrases and hide the wallets it closes.
    pub fn auto_lock(&mut self, ctx: &egui::Context, app: &mut App) {
        let input = ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key { .. }
                        | egui::Event::Text(_)
                        | egui::Event::PointerMoved(_)
                        | egui::Event::PointerButton { .. }
                        | egui::Event::MouseWheel { .. }
                        | egui::Event::Touch { .. }
                )
            })
        });
        if input {
            app.wallets.input_seq = app.wallets.input_seq.wrapping_add(1);
        }
        self.locking.retain(|f| app.wallets.open.contains_key(f));
        // A recovery phrase no backup dialog waits for (it was cancelled while the phrase
        // was being decrypted) goes at once.
        let awaited = match &self.dialog {
            Some(Dialog::Backup(b)) => b.waiting,
            _ => None,
        };
        if app
            .wallets
            .revealed
            .as_ref()
            .is_some_and(|r| Some(r.request) != awaited)
        {
            app.wallets.revealed = None;
        }
        if app.wallets.lock_seq == self.lock_seen {
            return;
        }
        self.lock_seen = app.wallets.lock_seq;
        self.dialog = None;
        self.dialog_scope = None;
        self.message = MessageForm::default();
        // A half-typed send is the wallet's business: it goes with the lock.
        self.send = SendForm::default();
        self.send_for = None;
        app.wallets.revealed = None;
        app.wallets.generated_mnemonic = None;
        self.locking.extend(app.wallets.open.keys().cloned());
    }

    /// Whether a wallet is open and not being locked.
    fn is_shown(&self, app: &App, file: &str) -> bool {
        app.wallets.open.contains_key(file) && !self.locking.contains(file)
    }

    fn backup_dialog(&mut self, key: &KeyView, index: usize) {
        self.open_dialog(Dialog::Backup(Box::new(BackupDialog {
            key_id: key.id.clone(),
            key_name: key_name(key, index),
            needs_passphrase: key.has_passphrase,
            ..Default::default()
        })));
    }

    /// Open a dialog: no request waits, no error shows, its first field takes the focus.
    fn open_dialog(&mut self, dialog: Dialog) {
        self.dialog = Some(dialog);
        self.dialog_wait = None;
        self.dialog_error = None;
        self.dialog_focus = true;
    }

    /// Focus a dialog's first field, once per dialog.
    fn focus_first(&mut self, r: &egui::Response) {
        if self.dialog_focus {
            r.request_focus();
            self.dialog_focus = false;
        }
    }

    /// Send a dialog's request and wait in the dialog for its answer: the notice
    /// carrying the request's tag closes it when done, or shows its failure. `wallet`
    /// (the file, or "" for a request on no wallet) names the operation shown meanwhile.
    fn submit(&mut self, _app: &App, cmd_tx: &CommandSender, wallet: &str, cmd: WalletCommand) {
        let request = self.next_request();
        self.dialog_wait = Some(DialogWait {
            request,
            wallet: wallet.to_string(),
        });
        self.dialog_error = None;
        send(
            cmd_tx,
            WalletCommand::Tagged {
                request,
                command: Box::new(cmd),
            },
        );
    }

    /// A dialog's last rows: its error, then the primary button (disabled while a request
    /// waits or `ok` is false; `enter` presses it too) and Cancel.
    fn dialog_footer(
        &mut self,
        ui: &mut Ui,
        app: &App,
        primary: &str,
        ok: bool,
        enter: bool,
        danger: bool,
    ) -> Footer {
        if let Some(e) = &self.dialog_error {
            ui.label(RichText::new(e).color(theme::ERROR));
        }
        let waiting = self.dialog_wait.as_ref().map(|w| {
            app.wallets
                .busy
                .get(&w.wallet)
                .cloned()
                .unwrap_or_else(|| "Working…".to_string())
        });
        let mut action = Footer::Nothing;
        ui.horizontal(|ui| {
            let button = if danger {
                danger_button(primary)
            } else {
                primary_button(primary)
            };
            let enabled = ok && waiting.is_none();
            if ui
                .add_enabled(enabled, button)
                .on_disabled_hover_text(if waiting.is_some() {
                    "Working…"
                } else {
                    "Fill in the fields above first"
                })
                .clicked()
                || (enter && enabled)
            {
                action = Footer::Submit;
            }
            if ui.button("Cancel").clicked() {
                action = Footer::Cancel;
            }
            if let Some(w) = waiting {
                ui.label(RichText::new(w).weak());
            }
        });
        action
    }

    pub fn show(&mut self, ui: &mut Ui, app: &mut App, cmd_tx: &CommandSender, close: bool) {
        if !self.files_asked {
            self.files_asked = true;
            send(cmd_tx, WalletCommand::RefreshFiles);
        }
        // A send form filled for a wallet since locked (by hand, or auto-lock) is dropped
        // rather than kept for the next unlock.
        if self
            .send_for
            .as_ref()
            .is_some_and(|(f, _)| !app.wallets.open.contains_key(f))
        {
            self.send = SendForm::default();
            self.send_for = None;
        }
        // Always on show, over the sidebar and the page, and never dismissable.
        egui::TopBottomPanel::top("wallet_experimental")
            .show_separator_line(false)
            .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                bottom: CARD_GAP as i8,
                ..Default::default()
            }))
            .show_inside(ui, |ui| {
                egui::Frame::NONE
                    .stroke(egui::Stroke::new(1.0_f32, theme::ERROR))
                    .corner_radius(4)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(
                                RichText::new(EXPERIMENTAL).color(theme::ERROR).strong(),
                            )
                            .wrap_mode(egui::TextWrapMode::Wrap),
                        );
                    });
            });
        egui::SidePanel::left("wallet_sidebar")
            .resizable(true)
            .show_separator_line(false)
            .default_width(SIDEBAR_WIDTH)
            .width_range(220.0..=480.0)
            .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                right: CARD_GAP as i8,
                ..Default::default()
            }))
            .show_inside(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| self.sidebar(ui, app, cmd_tx));
            });
        let table_height = (ui.available_height() - 3.0 * card_overhead(ui) - 160.0).max(160.0);
        egui::ScrollArea::vertical()
            .id_salt("wallet_page")
            .auto_shrink(false)
            .show(ui, |ui| self.page(ui, app, cmd_tx, table_height));
        self.dialogs(ui.ctx(), app, cmd_tx, close);
    }

    // --- Sidebar ---

    fn sidebar(&mut self, ui: &mut Ui, app: &mut App, cmd_tx: &CommandSender) {
        card(ui, "Wallets", |ui| {
            ui.horizontal(|ui| {
                if ui
                    .add(primary_button("Add wallet…"))
                    .on_hover_text("Create a new wallet, restore one from its recovery phrase or import a wallet file")
                    .clicked()
                {
                    self.start_wizard(None);
                }
                if ui
                    .small_button("⟳")
                    .on_hover_text("List the wallet files again")
                    .clicked()
                {
                    send(cmd_tx, WalletCommand::RefreshFiles);
                }
            });
            if let Some(e) = &app.wallets.storage_error {
                ui.label(RichText::new(e).color(theme::ERROR));
            }
            if let Some(b) = app.wallets.busy.get("") {
                ui.label(RichText::new(b).weak());
            }
            ui.add_space(4.0);
            if app.wallets.files.is_empty() {
                placeholder(ui, "No wallet yet");
            }
            let files = app.wallets.files.clone();
            for f in &files {
                let open = self.is_shown(app, &f.file);
                let selected = app.wallets.selected.as_deref() == Some(f.file.as_str());
                let at_wallet = selected
                    && open
                    && app
                        .wallets
                        .open
                        .get(&f.file)
                        .is_some_and(|w| self.scope_of(&f.file, w) == Scope::Wallet);
                ui.horizontal(|ui| {
                    wallet_icon(ui, open);
                    let text = RichText::new(f.display_name());
                    let text = if selected {
                        text.color(theme::TEXT_BRIGHT)
                    } else {
                        text
                    };
                    let r = ui.selectable_label(at_wallet, text);
                    let r = r.on_hover_text(format!(
                        "File: {}.wallet\n{}",
                        f.file,
                        if open {
                            "Open: click for the whole wallet"
                        } else {
                            "Locked: click to unlock"
                        }
                    ));
                    if r.clicked() {
                        if open {
                            app.wallets.selected = Some(f.file.clone());
                            self.scope.insert(f.file.clone(), Scope::Wallet);
                        } else {
                            self.open_dialog(Dialog::Open {
                                file: f.file.clone(),
                                password: Pw::default(),
                            });
                        }
                    }
                    r.context_menu(|ui| self.wallet_menu(ui, cmd_tx, &f.file, open));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.menu_button("⋯", |ui| self.wallet_menu(ui, cmd_tx, &f.file, open));
                        if let Some(b) = app.wallets.busy.get(&f.file) {
                            ui.label(RichText::new(b).weak());
                        } else if let Some(w) = app.wallets.open.get(&f.file) {
                            ui.label(RichText::new(kas_u(app, spendable(w))).weak());
                        }
                    });
                });
            }
        });
        // The selected wallet's keys and accounts.
        let Some(file) = app
            .wallets
            .selected
            .clone()
            .filter(|f| self.is_shown(app, f))
        else {
            return;
        };
        let wallet = app.wallets.open[&file].clone();
        ui.add_space(CARD_GAP);
        card(ui, "Accounts", |ui| {
            // An account row is highlighted only while the page shows it.
            let selected_id = (self.scope_of(&file, &wallet) == Scope::Account)
                .then(|| app.wallets.selected_account_of(&file).map(|a| a.id.clone()))
                .flatten();
            for (i, key) in wallet.keys.iter().enumerate() {
                ui.horizontal(|ui| {
                    let name = key_name(key, i);
                    let r = ui
                        .label(RichText::new(format!("🔑 {name}")).color(theme::LABEL))
                        .on_hover_text(format!(
                            "A recovery phrase (BIP32 key){}\n{}\nId: {}",
                            if key.has_passphrase {
                                ", with a BIP39 passphrase"
                            } else {
                                ""
                            },
                            if key.backed_up {
                                "Backed up"
                            } else {
                                "NOT backed up"
                            },
                            key.id
                        ));
                    r.context_menu(|ui| self.key_menu(ui, &wallet, key, i));
                    if !key.backed_up
                        && ui
                            .small_button(RichText::new("⚠ Back up").color(theme::WARN))
                            .on_hover_text("Its recovery phrase isn't backed up yet")
                            .clicked()
                    {
                        self.backup_dialog(key, i);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.menu_button("⋯", |ui| self.key_menu(ui, &wallet, key, i));
                    });
                });
                for a in wallet
                    .accounts
                    .iter()
                    .filter(|a| a.key_id.as_deref() == Some(key.id.as_str()))
                {
                    self.account_row(ui, app, &file, a, selected_id.as_deref());
                }
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    if ui
                        .small_button("+ Account")
                        .on_hover_text("A new HD account on this key, at the next BIP44 index")
                        .clicked()
                    {
                        self.new_account_dialog(&wallet, key);
                    }
                });
            }
            let loose: Vec<&AccountView> = wallet
                .accounts
                .iter()
                .filter(|a| a.key_id.is_none())
                .collect();
            if !loose.is_empty() {
                ui.label(RichText::new("👁 Watch-only").color(theme::LABEL));
                for a in loose {
                    self.account_row(ui, app, &file, a, selected_id.as_deref());
                }
            }
            ui.add_space(4.0);
            ui.menu_button("Add…", |ui| self.add_menu(ui))
                .response
                .on_hover_text("Another recovery phrase, or a watch-only account");
        });
    }

    /// The "Add…" menu: another key, or a watch-only account.
    fn add_menu(&mut self, ui: &mut Ui) {
        if ui
            .button("Add key…")
            .on_hover_text("Add another recovery phrase to this wallet")
            .clicked()
        {
            self.add_key_dialog();
            ui.close();
        }
        if ui
            .button("Add watch-only…")
            .on_hover_text("Follow an account by its extended public key, without its keys")
            .clicked()
        {
            self.add_watch_only_dialog();
            ui.close();
        }
    }

    /// The scope on show for a wallet: the one picked, else the wallet itself when it
    /// has several accounts, its one account otherwise.
    fn scope_of(&self, file: &str, wallet: &OpenWalletView) -> Scope {
        self.scope
            .get(file)
            .copied()
            .unwrap_or(if wallet.accounts.len() > 1 {
                Scope::Wallet
            } else {
                Scope::Account
            })
    }

    fn add_key_dialog(&mut self) {
        self.open_dialog(Dialog::AddKey {
            mnemonic: Pw::default(),
            use_passphrase: false,
            passphrase: Pw::default(),
            password: Pw::default(),
            accounts: "1".into(),
        });
    }

    fn add_watch_only_dialog(&mut self) {
        self.open_dialog(Dialog::ImportXpub {
            name: String::new(),
            xpub: String::new(),
            password: Pw::default(),
        });
    }

    /// A wallet row's menu (⋯ and right-click).
    fn wallet_menu(&mut self, ui: &mut Ui, cmd_tx: &CommandSender, file: &str, open: bool) {
        if open {
            if ui.button("Lock").clicked() {
                send(cmd_tx, WalletCommand::Close(file.to_string()));
                ui.close();
            }
        } else if ui.button("Unlock…").clicked() {
            self.open_dialog(Dialog::Open {
                file: file.to_string(),
                password: Pw::default(),
            });
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(!open, Button::new("Delete…"))
            .on_hover_text(if open {
                "Lock the wallet first"
            } else {
                "Move the wallet file to the trash folder"
            })
            .clicked()
        {
            self.open_dialog(Dialog::Delete {
                file: file.to_string(),
                typed: String::new(),
            });
            ui.close();
        }
    }

    /// Open the New account dialog for a key, at the index after its highest.
    fn new_account_dialog(&mut self, wallet: &OpenWalletView, key: &KeyView) {
        let next = wallet
            .accounts
            .iter()
            .filter(|a| a.key_id.as_deref() == Some(key.id.as_str()))
            .filter_map(|a| a.account_index)
            .max()
            .map_or(0, |m| m + 1);
        self.open_dialog(Dialog::NewAccount {
            key_id: key.id.clone(),
            needs_passphrase: key.has_passphrase,
            name: String::new(),
            index: next,
            password: Pw::default(),
            passphrase: Pw::default(),
        });
    }

    fn find_accounts_dialog(&mut self, key: &KeyView) {
        self.open_dialog(Dialog::FindAccounts {
            key_id: key.id.clone(),
            needs_passphrase: key.has_passphrase,
            password: Pw::default(),
            passphrase: Pw::default(),
        });
    }

    /// A key row's menu (⋯ and right-click).
    fn key_menu(&mut self, ui: &mut Ui, wallet: &OpenWalletView, key: &KeyView, index: usize) {
        if ui
            .button("New account…")
            .on_hover_text("A new HD account on this key, at the next BIP44 index")
            .clicked()
        {
            self.new_account_dialog(wallet, key);
            ui.close();
        }
        if ui
            .button("Find used accounts…")
            .on_hover_text(
                "Look on the node for this key's accounts that hold or held funds and add \
                 those the wallet lacks",
            )
            .clicked()
        {
            self.find_accounts_dialog(key);
            ui.close();
        }
        ui.separator();
        if ui
            .button(if key.backed_up {
                "Show recovery phrase…"
            } else {
                "Back up recovery phrase…"
            })
            .clicked()
        {
            self.backup_dialog(key, index);
            ui.close();
        }
    }

    /// Open the create wizard: at its first choice, or past it for a new (`Some(false)`)
    /// or restored (`Some(true)`) wallet.
    fn start_wizard(&mut self, import: Option<bool>) {
        let request = self.next_request();
        self.open_dialog(Dialog::Create(Box::new(CreateWizard {
            words: 24,
            accounts: "1".into(),
            request,
            import: import.unwrap_or(false),
            step: if import.is_some() {
                CreateStep::Name
            } else {
                CreateStep::Kind
            },
            ..Default::default()
        })));
    }

    fn account_row(
        &mut self,
        ui: &mut Ui,
        app: &mut App,
        file: &str,
        a: &AccountView,
        selected: Option<&str>,
    ) {
        ui.horizontal(|ui| {
            ui.add_space(14.0);
            let is = selected == Some(a.id.as_str());
            let r = ui.selectable_label(is, account_title(a));
            let r = r.on_hover_text(format!(
                "{}{}\nId: {}",
                a.kind_label(),
                a.account_index
                    .map(|i| format!(" | m/44'/111111'/{i}'"))
                    .unwrap_or_default(),
                a.id
            ));
            if r.clicked() {
                app.wallets
                    .selected_account
                    .insert(file.to_string(), a.id.clone());
                self.scope.insert(file.to_string(), Scope::Account);
            }
            r.context_menu(|ui| {
                if ui.button("Rename…").clicked() {
                    self.open_dialog(Dialog::RenameAccount {
                        account: a.id.clone(),
                        name: a.name.clone().unwrap_or_default(),
                        password: Pw::default(),
                    });
                    ui.close();
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let b = a
                    .balance
                    .map(|_| kas(spendable_of(a)))
                    .unwrap_or_else(|| "—".into());
                ui.label(RichText::new(b).weak())
                    .on_hover_text("Spendable now");
            });
        });
    }

    // --- The page ---

    fn page(&mut self, ui: &mut Ui, app: &mut App, cmd_tx: &CommandSender, table_height: f32) {
        self.privacy_note(ui, app);
        let Some(file) = app
            .wallets
            .selected
            .clone()
            .filter(|f| self.is_shown(app, f))
        else {
            self.empty_page(ui);
            return;
        };
        let wallet = app.wallets.open[&file].clone();
        // The account selected changed (a sidebar click, an account just created): the
        // page shows that account.
        let selected_now = app.wallets.selected_account.get(&file).cloned();
        if selected_now != self.account_seen.get(&file).cloned() {
            match selected_now {
                Some(id) => {
                    self.account_seen.insert(file.clone(), id);
                }
                None => {
                    self.account_seen.remove(&file);
                }
            }
            self.scope.insert(file.clone(), Scope::Account);
        }
        let scope = self.scope_of(&file, &wallet);
        let account_on_show = match scope {
            Scope::Wallet => None,
            Scope::Account => app.wallets.selected_account_of(&file).cloned(),
        };
        // Header: the wallet and the account on show, the sync state and the views.
        let title = match (scope, &account_on_show) {
            (Scope::Wallet, _) => format!(
                "Wallet: {} | {}",
                wallet.file.display_name(),
                plural(wallet.accounts.len(), "account")
            ),
            (Scope::Account, Some(a)) => format!(
                "Wallet: {} | Account: {}",
                wallet.file.display_name(),
                account_title(a)
            ),
            (Scope::Account, None) => format!("Wallet: {}", wallet.file.display_name()),
        };
        card_with_header(
            ui,
            &title,
            self,
            |ui, this| {
                if scope == Scope::Account
                    && ui
                        .small_button("▴ Wallet")
                        .on_hover_text(
                            "The whole wallet: every account's holdings, history and UTXOs",
                        )
                        .clicked()
                {
                    this.scope.insert(file.clone(), Scope::Wallet);
                }
                if ui
                    .small_button("Lock")
                    .on_hover_text("Close the wallet; its password opens it again")
                    .clicked()
                {
                    send(cmd_tx, WalletCommand::Close(file.clone()));
                }
            },
            |ui, this| {
                ui.horizontal(|ui| {
                    let (text, color, hover) = sync_chip(&wallet.sync);
                    let r = ui.label(RichText::new(text).color(color));
                    if let Some(h) = hover {
                        r.on_hover_text(h);
                    }
                    ui.label(RichText::new(format!("| {}", wallet.network)).weak());
                    if app.connection == ActiveConnection::Resolver {
                        ui.label(RichText::new("| public node ⚠").color(theme::WARN))
                            .on_hover_text(RESOLVER_PRIVACY);
                    }
                });
                let total = wallet.total();
                for (i, key) in wallet.keys.iter().enumerate() {
                    if key.backed_up {
                        continue;
                    }
                    ui.horizontal(|ui| {
                        let funds = if total.mature + total.pending > 0 {
                            ", and the wallet holds funds"
                        } else {
                            ""
                        };
                        ui.label(
                            RichText::new(format!(
                                "⚠ {}'s recovery phrase isn't backed up{funds}: without it, a lost \
                                 file or password loses the funds.",
                                key_name(key, i)
                            ))
                            .color(theme::WARN),
                        );
                        if ui.button("Back up now…").clicked() {
                            this.backup_dialog(key, i);
                        }
                    });
                }
                ui.horizontal(|ui| {
                    match scope {
                        Scope::Wallet => {
                            for v in WalletView::ALL {
                                if ui
                                    .selectable_label(this.wallet_view == v, v.label())
                                    .clicked()
                                {
                                    this.wallet_view = v;
                                }
                            }
                        }
                        Scope::Account => {
                            for v in View::MAIN {
                                if ui.selectable_label(this.view == v, v.label()).clicked() {
                                    this.view = v;
                                }
                            }
                            let tool = this.view.is_tool();
                            let text = if tool {
                                RichText::new(format!("Tools: {} ▾", this.view.label()))
                                    .color(theme::TEXT_BRIGHT)
                            } else {
                                RichText::new("Tools ▾")
                            };
                            ui.menu_button(text, |ui| {
                                for v in View::TOOLS {
                                    if ui.selectable_label(this.view == v, v.label()).clicked() {
                                        this.view = v;
                                        ui.close();
                                    }
                                }
                            });
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        match &account_on_show {
                            Some(a) => {
                                let b = a
                                    .balance
                                    .map(|_| kas_usd(app, spendable_of(a)))
                                    .unwrap_or_else(|| "—".into());
                                ui.label(b).on_hover_text(format!(
                                    "Spendable now in this account | wallet total {}",
                                    kas_u(app, spendable(&wallet))
                                ));
                                ui.label(RichText::new("Spendable").color(theme::LABEL));
                            }
                            None => {
                                ui.label(kas_usd(app, spendable(&wallet)))
                                    .on_hover_text("Spendable across every account of the wallet");
                                ui.label(RichText::new("Wallet total").color(theme::LABEL));
                            }
                        }
                    });
                });
            },
        );
        ui.add_space(CARD_GAP);
        if scope == Scope::Wallet {
            match self.wallet_view {
                WalletView::Overview => {
                    self.wallet_overview(ui, app, cmd_tx, &file, &wallet, table_height)
                }
                WalletView::History => {
                    self.wallet_history(ui, app, cmd_tx, &file, &wallet, table_height)
                }
                WalletView::Utxos => {
                    self.wallet_utxos(ui, app, cmd_tx, &file, &wallet, table_height)
                }
                WalletView::Keys => self.wallet_keys(ui, app, cmd_tx, &file, &wallet),
            }
            return;
        }
        let Some(account) = account_on_show else {
            card(ui, "Account", |ui| {
                placeholder(ui, "This wallet has no account yet: add one in the list.")
            });
            return;
        };
        match self.view {
            View::Overview => self.overview(ui, app, cmd_tx, &file, &account, &wallet),
            View::Send => self.send_view(ui, app, cmd_tx, &file, &account, &wallet),
            View::Receive => self.receive_view(ui, app, cmd_tx, &file, &account, table_height),
            View::History => self.history(ui, app, cmd_tx, &file, &account, table_height),
            View::Addresses => self.addresses(ui, cmd_tx, &file, &account, table_height),
            View::Utxos => self.utxos(ui, app, cmd_tx, &file, &account, table_height),
            View::Details => self.details_view(ui, app, cmd_tx, &file, &account),
            View::Message => self.message_view(ui, app, cmd_tx, &file, &account),
            View::Offline => self.offline_view(ui, app, cmd_tx, &file, &account),
        }
    }

    /// The page while no wallet is open.
    fn empty_page(&mut self, ui: &mut Ui) {
        card(ui, "Wallet", |ui| {
            placeholder(ui, "Unlock a wallet in the sidebar, or add one");
        });
    }

    /// While wallets are open on the public resolver (it hands their addresses to a node
    /// run by someone else) or on an unencrypted connection to another machine.
    fn privacy_note(&mut self, ui: &mut Ui, app: &App) {
        let note = match &app.connection {
            ActiveConnection::Resolver => RESOLVER_PRIVACY,
            ActiveConnection::Url(url) if x4kas_core::config::unencrypted_remote(url) => {
                UNENCRYPTED_NODE
            }
            _ => return,
        };
        if self.privacy_dismissed || !app.wallets.open.keys().any(|f| self.is_shown(app, f)) {
            return;
        }
        ui.horizontal_top(|ui| {
            // The text wraps in what is left beside the close button.
            let width = ui.available_width() - 40.0;
            ui.scope(|ui| {
                ui.set_max_width(width);
                ui.add(
                    egui::Label::new(RichText::new(format!("⚠ {note}")).color(theme::WARN))
                        .wrap_mode(egui::TextWrapMode::Wrap),
                );
            });
            if ui
                .small_button("×")
                .on_hover_text("Hide until the next launch")
                .clicked()
            {
                self.privacy_dismissed = true;
            }
        });
        ui.add_space(4.0);
    }

    fn overview(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
        wallet: &OpenWalletView,
    ) {
        weighted_columns(ui, [3.0, 2.0], 380.0, |[left, right]| {
            card(left, "Balance", |ui| {
                // The spendable balance as the headline figure.
                match a.balance {
                    Some(b) => {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(kas_u(app, spendable_of(a)))
                                    .size(HERO_FONT)
                                    .color(theme::TEXT_BRIGHT),
                            );
                            if let Some(u) = usd(app, spendable_of(a)) {
                                ui.label(RichText::new(u).weak());
                            }
                        });
                        ui.label(RichText::new("spendable").weak()).on_hover_text(
                            "Mature UTXOs that aren't frozen: what a send can use now",
                        );
                        let _ = b;
                    }
                    None => {
                        ui.label(RichText::new("—").size(HERO_FONT).color(theme::TEXT_DIM));
                    }
                }
                ui.add_space(6.0);
                let frozen: u64 = a.utxos.iter().filter(|u| u.frozen).map(|u| u.amount).sum();
                kv_grid(ui, "wallet_balance", |ui| {
                    let b = a.balance;
                    kv(
                        ui,
                        "Pending",
                        b.map(|b| kas_usd(app, b.pending)).unwrap_or("—".into()),
                    );
                    kv_with(ui, "Outgoing", |ui| {
                        ui.label(b.map(|b| kas_usd(app, b.outgoing)).unwrap_or("—".into()))
                            .on_hover_text(
                                "Spent by a transaction of yours the node hasn't accepted yet",
                            );
                    });
                    kv_with(ui, "Frozen", |ui| {
                        ui.label(kas_usd(app, frozen))
                            .on_hover_text("Kept out of automatic selection (UTXOs › Freeze)");
                    });
                    kv_with(ui, "UTXOs", |ui| {
                        ui.label(
                            b.map(|b| {
                                format!(
                                    "{} mature | {} pending | {} stasis",
                                    b.mature_utxos, b.pending_utxos, b.stasis_utxos
                                )
                            })
                            .unwrap_or("—".into()),
                        )
                        .on_hover_text(
                            "Mature: spendable. Pending: received, not matured yet. Stasis: a \
                             mining reward in its waiting period.",
                        );
                    });
                });
                if wallet.accounts.len() > 1 {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "Wallet total: {} across {} accounts",
                            kas_usd(app, spendable(wallet)),
                            wallet.accounts.len()
                        ))
                        .weak(),
                    );
                }
            });
            card(right, "Receive", |ui| {
                match self.receive_shown(file, a) {
                    Some((index, r)) => {
                        address_bare(ui, &r);
                        ui.horizontal(|ui| {
                            if let Some(i) = index {
                                ui.label(RichText::new(format!("receive address #{i}")).weak());
                            }
                            if ui
                                .small_button("Copy address")
                                .on_hover_text("Copy the address")
                                .clicked()
                            {
                                ui.ctx().copy_text(r.clone());
                            }
                        });
                    }
                    None => placeholder(ui, "—"),
                }
                ui.add_space(6.0);
                if ui
                    .button("QR code and payment request ▸")
                    .on_hover_text("The Receive view")
                    .clicked()
                {
                    self.view = View::Receive;
                }
                if a.receive_gap > GAP_LIMIT {
                    ui.label(
                        RichText::new(format!(
                            "⚠ {} unused receive addresses in a row: hand one out again rather \
                             than deriving more (Receive says why).",
                            a.receive_gap
                        ))
                        .color(theme::WARN),
                    );
                }
            });
        });
        ui.add_space(CARD_GAP);
        let page = self.ensure_history(app, cmd_tx, file, a);
        card_with_header(
            ui,
            "Recent activity",
            self,
            |ui, this| {
                if ui.small_button("See all").clicked() {
                    this.view = View::History;
                }
            },
            |ui, _| {
                let rows: Vec<&HistoryRow> = page
                    .rows
                    .iter()
                    .filter(|r| !hidden_by_default(r.kind))
                    .take(RECENT_ROWS)
                    .collect();
                if rows.is_empty() {
                    placeholder(
                        ui,
                        if page.loading {
                            "Loading…"
                        } else if let Some(e) = &page.error {
                            e
                        } else {
                            "No transactions yet"
                        },
                    );
                    return;
                }
                let row_height = table_row_height(ui);
                let height = row_height * (rows.len() as f32 + 1.5);
                let table = page_table(ui, height)
                    .column(Column::auto().at_least(150.0))
                    .column(Column::auto().at_least(80.0))
                    .column(Column::auto().at_least(110.0))
                    .column(Column::remainder().at_least(200.0));
                table_header(table, &["Time", "Kind", "Amount", "Transaction"]).body(|body| {
                    table_rows(body, row_height, rows.len(), |row| {
                        let r = rows[row.index()];
                        row.col(|ui| {
                            history_time(ui, r);
                        });
                        row.col(|ui| {
                            history_kind(ui, r);
                        });
                        row.col(|ui| {
                            ui.label(history_amount(r));
                        });
                        row.col(|ui| transaction_id(ui, &r.txid));
                    });
                });
            },
        );
    }

    /// The whole wallet: every account's holdings, then the newest activity across
    /// them. A click on an account opens its Overview.
    /// The whole wallet: its balance, each account's holdings (a click opens the
    /// account) and the newest activity across accounts.
    fn wallet_overview(
        &mut self,
        ui: &mut Ui,
        app_mut: &mut App,
        cmd_tx: &CommandSender,
        file: &str,
        wallet: &OpenWalletView,
        height: f32,
    ) {
        let app: &App = app_mut;
        let with_usd = price(app).is_some();
        let n = wallet.accounts.len();
        let total = wallet.total();
        let frozen: u64 = wallet
            .accounts
            .iter()
            .flat_map(|a| a.utxos.iter())
            .filter(|u| u.frozen)
            .map(|u| u.amount)
            .sum();
        card(ui, "Balance", |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(kas_u(app, spendable(wallet)))
                        .size(HERO_FONT)
                        .color(theme::TEXT_BRIGHT),
                );
                if let Some(u) = usd(app, spendable(wallet)) {
                    ui.label(RichText::new(u).weak());
                }
            });
            ui.label(RichText::new(format!("spendable across {}", plural(n, "account"))).weak())
                .on_hover_text("Mature UTXOs that aren't frozen, every account together");
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "pending {} | outgoing {} | frozen {} | UTXOs: {} mature, {} pending, {} \
                     stasis",
                    kas_u(app, total.pending),
                    kas_u(app, total.outgoing),
                    kas_u(app, frozen),
                    total.mature_utxos,
                    total.pending_utxos,
                    total.stasis_utxos
                ))
                .weak(),
            )
            .on_hover_text(
                "Pending: received, not matured yet. Outgoing: spent by a transaction of \
                 yours the node hasn't accepted yet. Frozen: kept out of automatic selection.",
            );
        });
        ui.add_space(CARD_GAP);
        let mut pick: Option<String> = None;
        card(ui, "Holdings", |ui| {
            let row_height = table_row_height(ui);
            if n == 0 {
                placeholder(ui, "This wallet has no account yet: add one in the list.");
                return;
            }
            let mut table = page_table(ui, row_height * (n as f32 + 1.5))
                .id_salt("wallet_holdings")
                .column(Column::remainder().at_least(160.0).clip(true))
                .column(Column::exact(100.0))
                .column(Column::exact(130.0))
                .column(Column::exact(110.0))
                .column(Column::exact(110.0))
                .column(Column::exact(60.0));
            if with_usd {
                table = table.column(Column::exact(100.0));
            }
            let mut titles = vec!["Account", "Kind", "Spendable", "Pending", "Frozen", "UTXOs"];
            if with_usd {
                titles.push("USD");
            }
            table_header(table, &titles).body(|body| {
                table_rows(body, row_height, n, |row| {
                    let a = &wallet.accounts[row.index()];
                    let frozen: u64 = a.utxos.iter().filter(|u| u.frozen).map(|u| u.amount).sum();
                    row.col(|ui| {
                        if ui
                            .link(RichText::new(account_title(a)).color(theme::TEXT_BRIGHT))
                            .on_hover_text("Open the account")
                            .clicked()
                        {
                            pick = Some(a.id.clone());
                        }
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(a.kind_label()).weak());
                    });
                    row.col(|ui| {
                        ui.label(
                            a.balance
                                .map(|_| kas(spendable_of(a)))
                                .unwrap_or("—".into()),
                        );
                    });
                    row.col(|ui| {
                        ui.label(a.balance.map(|b| kas(b.pending)).unwrap_or("—".into()));
                    });
                    row.col(|ui| {
                        ui.label(if frozen > 0 {
                            RichText::new(kas(frozen)).color(theme::ACCENT)
                        } else {
                            RichText::new("0").weak()
                        });
                    });
                    row.col(|ui| {
                        ui.label(
                            a.balance
                                .map(|b| (b.mature_utxos + b.pending_utxos).to_string())
                                .unwrap_or("—".into()),
                        );
                    });
                    if with_usd {
                        row.col(|ui| {
                            ui.label(
                                RichText::new(usd(app, spendable_of(a)).unwrap_or("—".into()))
                                    .weak(),
                            );
                        });
                    }
                    if row.response().clicked() {
                        pick = Some(a.id.clone());
                    }
                });
            });
        });
        ui.add_space(CARD_GAP);
        // The newest records of every account, merged.
        let mut rows: Vec<(String, HistoryRow)> = Vec::new();
        let mut loading = false;
        for a in &wallet.accounts {
            let page = self.ensure_history(app, cmd_tx, file, a);
            loading |= page.loading;
            rows.extend(
                page.rows
                    .iter()
                    .filter(|r| !hidden_by_default(r.kind))
                    .cloned()
                    .map(|r| (account_title(a), r)),
            );
        }
        rows.sort_by(|x, y| {
            y.1.time_ms
                .cmp(&x.1.time_ms)
                .then(y.1.block_daa_score.cmp(&x.1.block_daa_score))
        });
        rows.truncate(WALLET_ACTIVITY_ROWS);
        card_with_header(
            ui,
            "Recent activity",
            self,
            |ui, this| {
                if ui
                    .small_button("History ▸")
                    .on_hover_text("Every account's history, merged")
                    .clicked()
                {
                    this.wallet_view = WalletView::History;
                }
            },
            |ui, _this| {
                if rows.is_empty() {
                    placeholder(
                        ui,
                        if loading {
                            "Loading…"
                        } else {
                            "No transactions yet"
                        },
                    );
                    return;
                }
                let row_height = table_row_height(ui);
                let table = page_table(ui, height.min(row_height * (rows.len() as f32 + 1.5)))
                    .id_salt("wallet_activity")
                    .column(Column::exact(150.0))
                    .column(Column::exact(130.0))
                    .column(Column::exact(110.0))
                    .column(Column::exact(120.0))
                    .column(Column::remainder().at_least(160.0).clip(true));
                table_header(table, &["Time", "Account", "Kind", "Amount", "Transaction"]).body(
                    |body| {
                        table_rows(body, row_height, rows.len(), |row| {
                            let (account, r) = &rows[row.index()];
                            row.col(|ui| {
                                history_time(ui, r);
                            });
                            row.col(|ui| {
                                ui.label(account);
                            });
                            row.col(|ui| {
                                history_kind(ui, r);
                            });
                            row.col(|ui| {
                                ui.label(history_amount(r));
                            });
                            row.col(|ui| transaction_id(ui, &r.txid));
                        });
                    },
                );
            },
        );
        if let Some(id) = pick {
            self.show_account(app_mut, file, id);
            self.view = View::Overview;
        }
    }

    /// Show an account of the wallet: select it and switch the page to it.
    fn show_account(&mut self, app: &mut App, file: &str, id: String) {
        app.wallets
            .selected_account
            .insert(file.to_string(), id.clone());
        self.account_seen.insert(file.to_string(), id);
        self.scope.insert(file.to_string(), Scope::Account);
    }

    /// Every account's history, merged newest first, with the account on each row.
    fn wallet_history(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        wallet: &OpenWalletView,
        height: f32,
    ) {
        let pages: Vec<(&AccountView, HistoryPage)> = wallet
            .accounts
            .iter()
            .map(|a| (a, self.ensure_history(app, cmd_tx, file, a)))
            .collect();
        let refs: Vec<(&AccountView, &HistoryPage)> = pages.iter().map(|(a, p)| (*a, p)).collect();
        let h = self.history_rows(&refs, true);
        card_with_header(
            ui,
            "History",
            self,
            |ui, this| {
                ui.add(
                    TextEdit::singleline(&mut this.history_filter)
                        .hint_text("filter: account, label, address, txid")
                        .desired_width(200.0),
                );
                ui.checkbox(&mut this.history_all, "Show all records")
                    .on_hover_text(
                        "Change outputs and consolidation steps too: the wallet's own \
                         bookkeeping, hidden by default",
                    );
                ui.menu_button("Export CSV ▾", |ui| {
                    for a in &wallet.accounts {
                        if ui.button(account_title(a)).clicked() {
                            send(
                                cmd_tx,
                                WalletCommand::ExportHistory {
                                    file: file.into(),
                                    account: a.id.clone(),
                                },
                            );
                            ui.close();
                        }
                    }
                })
                .response
                .on_hover_text("One account's whole history, with labels, under ~/.x4kas/exports/");
                if ui.small_button("⟳").on_hover_text("Reload").clicked() {
                    for a in &wallet.accounts {
                        send(
                            cmd_tx,
                            WalletCommand::History {
                                file: file.into(),
                                account: a.id.clone(),
                                start: 0,
                                count: HISTORY_PAGE,
                            },
                        );
                    }
                }
            },
            |ui, this| {
                if !this.history_body(ui, app, file, &h, true, height) {
                    return;
                }
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} of {} records shown across {}",
                            h.rows.len(),
                            h.total,
                            plural(wallet.accounts.len(), "account")
                        ))
                        .weak(),
                    );
                    if h.hidden > 0 && !this.history_all {
                        ui.label(
                            RichText::new(format!(
                                "| {} change and consolidation records hidden",
                                h.hidden
                            ))
                            .weak(),
                        );
                    }
                    let more: Vec<&(&AccountView, HistoryPage)> = pages
                        .iter()
                        .filter(|(_, p)| (p.rows.len() as u64) < p.total)
                        .collect();
                    if h.loading {
                        ui.label(RichText::new("loading…").weak());
                    } else if !more.is_empty()
                        && ui
                            .button("Load older")
                            .on_hover_text("The next page of every account that has one")
                            .clicked()
                    {
                        for (a, p) in more {
                            send(
                                cmd_tx,
                                WalletCommand::History {
                                    file: file.into(),
                                    account: a.id.clone(),
                                    start: p.rows.len() as u64,
                                    count: HISTORY_PAGE,
                                },
                            );
                        }
                    }
                });
            },
        );
    }

    /// Every account's UTXOs, with the account on each row. Selection, freezing and
    /// "Select spendable" work across accounts; a send needs the selection within one.
    fn wallet_utxos(
        &mut self,
        ui: &mut Ui,
        app_mut: &mut App,
        cmd_tx: &CommandSender,
        file: &str,
        wallet: &OpenWalletView,
        height: f32,
    ) {
        let app: &App = app_mut;
        let accounts: Vec<&AccountView> = wallet.accounts.iter().collect();
        let mut go_send: Option<(String, SendForm)> = None;
        card(ui, "UTXOs", |ui| {
            go_send = self.utxo_controls(ui, app, cmd_tx, file, &accounts);
            let truncated: Vec<String> = accounts
                .iter()
                .filter(|a| a.utxos_truncated)
                .map(|a| account_title(a))
                .collect();
            if !truncated.is_empty() {
                ui.label(
                    RichText::new(format!(
                        "Only the newest UTXOs of {} are listed",
                        truncated.join(", ")
                    ))
                    .color(theme::WARN),
                );
            }
            self.utxo_filter_row(ui);
            let shown = shown_utxos(
                accounts
                    .iter()
                    .flat_map(|a| a.utxos.iter().map(move |u| (*a, u))),
                &self.utxo_filter,
                self.utxo_state,
                self.utxo_sort,
            );
            if shown.is_empty() {
                placeholder(
                    ui,
                    if accounts.iter().all(|a| a.utxos.is_empty()) {
                        "No UTXOs: the wallet holds nothing"
                    } else {
                        "No UTXO matches the filter"
                    },
                );
                return;
            }
            self.utxo_table(ui, app, file, &shown, true, height);
            utxo_footer(ui, app, shown.len(), &accounts);
        });
        if let Some((account, form)) = go_send {
            self.show_account(app_mut, file, account.clone());
            self.start_send((file.to_string(), account), form);
        }
    }

    /// The wallet's keys with their backup state and accounts, and the wallet file
    /// itself: its name, password and labels.
    fn wallet_keys(
        &mut self,
        ui: &mut Ui,
        _app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        wallet: &OpenWalletView,
    ) {
        card(ui, "Keys", |ui| {
            if wallet.keys.is_empty() {
                placeholder(
                    ui,
                    "No recovery phrase: the wallet holds only watch-only accounts",
                );
            }
            for (i, key) in wallet.keys.iter().enumerate() {
                let accounts = wallet
                    .accounts
                    .iter()
                    .filter(|a| a.key_id.as_deref() == Some(key.id.as_str()))
                    .count();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("🔑 {}", key_name(key, i))).color(theme::TEXT_BRIGHT),
                    )
                    .on_hover_text(format!("A recovery phrase (BIP32 key)\nId: {}", key.id));
                    ui.label(
                        RichText::new(format!(
                            "| {} | {}",
                            plural(accounts, "account"),
                            if key.has_passphrase {
                                "with a BIP39 passphrase"
                            } else {
                                "no BIP39 passphrase"
                            }
                        ))
                        .weak(),
                    );
                    if key.backed_up {
                        ui.label(RichText::new("| backed up").color(theme::OK))
                            .on_hover_text("Its recovery phrase was written down and checked");
                    } else {
                        ui.label(RichText::new("| ⚠ not backed up").color(theme::WARN))
                            .on_hover_text(
                                "Without its recovery phrase, a lost file or password loses \
                                 the funds",
                            );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button(if key.backed_up {
                                "Show recovery phrase…"
                            } else {
                                "Back up recovery phrase…"
                            })
                            .clicked()
                        {
                            self.backup_dialog(key, i);
                        }
                        if ui
                            .small_button("Find used accounts…")
                            .on_hover_text(
                                "Look on the node for this key's accounts that hold or held \
                                 funds and add those the wallet lacks",
                            )
                            .clicked()
                        {
                            self.find_accounts_dialog(key);
                        }
                        if ui
                            .small_button("New account…")
                            .on_hover_text("A new HD account on this key, at the next BIP44 index")
                            .clicked()
                        {
                            self.new_account_dialog(wallet, key);
                        }
                    });
                });
            }
            let watch = wallet
                .accounts
                .iter()
                .filter(|a| a.key_id.is_none())
                .count();
            if watch > 0 {
                ui.label(
                    RichText::new(format!(
                        "👁 {} watch-only: followed by their extended public keys, without keys \
                         to sign",
                        plural(watch, "account")
                    ))
                    .weak(),
                );
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui
                    .button("Add key…")
                    .on_hover_text("Add another recovery phrase to this wallet")
                    .clicked()
                {
                    self.add_key_dialog();
                }
                if ui
                    .button("Add watch-only…")
                    .on_hover_text("Follow an account by its extended public key, without its keys")
                    .clicked()
                {
                    self.add_watch_only_dialog();
                }
            });
        });
        ui.add_space(CARD_GAP);
        card(ui, "Wallet file", |ui| {
            kv_grid(ui, "wallet_file", |ui| {
                kv(ui, "Name", wallet.file.display_name());
                kv(ui, "File", format!("{file}.wallet"));
                kv(ui, "Network", &wallet.network);
                kv(ui, "Accounts", wallet.accounts.len().to_string());
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Rename…").clicked() {
                    self.open_dialog(Dialog::RenameWallet {
                        title: wallet.file.display_name().to_string(),
                        password: Pw::default(),
                    });
                }
                if ui.button("Change password…").clicked() {
                    self.open_dialog(Dialog::ChangePassword {
                        old: Pw::default(),
                        new: Pw::default(),
                        again: Pw::default(),
                    });
                }
                if ui
                    .button("Import labels (BIP329)…")
                    .on_hover_text("Labels from Sparrow, Electrum or another x4kas")
                    .clicked()
                {
                    self.open_dialog(Dialog::ImportLabels {
                        path: String::new(),
                    });
                }
                if ui
                    .button("Export labels (BIP329)")
                    .on_hover_text(
                        "Address, transaction and output labels, under ~/.x4kas/exports/",
                    )
                    .clicked()
                {
                    send(cmd_tx, WalletCommand::ExportLabels(file.to_string()));
                }
            });
            ui.label(
                RichText::new("Labels are kept beside the wallet file, not encrypted.").weak(),
            );
        });
    }

    /// The receive address on show for an account: one picked among those derived
    /// (`receive_index`), else the newest, with its index when it is known.
    fn receive_shown(&self, file: &str, a: &AccountView) -> Option<(Option<u32>, String)> {
        let mut derived: Vec<(u32, &str)> = a
            .addresses
            .iter()
            .filter(|x| x.chain == Chain::Receive)
            .map(|x| (x.index, x.address.as_str()))
            .collect();
        derived.sort_unstable_by_key(|(i, _)| *i);
        let key = (file.to_string(), a.id.clone());
        let picked = self
            .receive_index
            .get(&key)
            .and_then(|i| derived.iter().find(|(x, _)| x == i))
            .or(derived.last())
            .copied();
        match picked {
            Some((i, r)) => Some((Some(i), r.to_string())),
            None => a.receive_address.clone().map(|r| (None, r)),
        }
    }

    /// The account's history page, asked for once (again after new activity).
    fn ensure_history(
        &mut self,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
    ) -> HistoryPage {
        let key = (file.to_string(), a.id.clone());
        if app.wallets.notice_seq != self.history_seq {
            self.history_seq = app.wallets.notice_seq;
            self.history_asked.clear();
        }
        if let Some(w) = app.wallets.open.get(file)
            && self.history_sync.get(file) != Some(&w.sync)
        {
            self.history_sync.insert(file.to_string(), w.sync.clone());
            self.history_asked.retain(|k| {
                k.0 != file
                    || !app
                        .wallets
                        .history
                        .get(k)
                        .is_some_and(|p| p.error.is_some())
            });
        }
        if self.history_asked.insert(key.clone()) {
            send(
                cmd_tx,
                WalletCommand::History {
                    file: file.into(),
                    account: a.id.clone(),
                    start: 0,
                    count: HISTORY_PAGE,
                },
            );
        }
        app.wallets.history.get(&key).cloned().unwrap_or_default()
    }

    /// The Receive view: the address with its QR code, a payment request, the earlier
    /// addresses to hand out again.
    fn receive_view(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
        height: f32,
    ) {
        let shown = self.receive_shown(file, a);
        let key = (file.to_string(), a.id.clone());
        let (uri, amount) = match &shown {
            Some((_, r)) => self.payment_uri(r),
            None => (String::new(), Ok(None)),
        };
        weighted_columns(ui, [1.0, 1.0], 380.0, |[left, right]| {
            card(left, "Receive address", |ui| {
                let Some((index, r)) = &shown else {
                    placeholder(ui, "—");
                    return;
                };
                ui.horizontal_top(|ui| {
                    match self.qr.as_ref().map(|(_, q)| q).filter(|_| amount.is_ok()) {
                        Some(Ok(qr)) => {
                            qr_code(ui, qr, QR_SIZE).on_hover_text(if uri == *r {
                                "The address as a QR code"
                            } else {
                                "The payment link as a QR code: the address, the amount and the message"
                            });
                        }
                        Some(Err(e)) => {
                            ui.label(RichText::new(e).color(theme::ERROR));
                        }
                        None => {}
                    }
                    ui.vertical(|ui| {
                        if let Some(i) = index {
                            ui.label(RichText::new(format!("Receive address #{i}")).color(theme::LABEL));
                        }
                        address_in_groups(ui, r);
                        ui.add_space(4.0);
                        if ui
                            .button("Copy address")
                            .on_hover_text("Copy the address")
                            .clicked()
                        {
                            ui.ctx().copy_text(r.clone());
                        }
                        ui.add_space(8.0);
                        let enabled = a.is_hd() || a.watch_only;
                        let hover = if a.receive_gap >= GAP_LIMIT {
                            format!(
                                "Derive the next receive address. {} unused ones already lead up to it: \
                                 past {GAP_LIMIT}, other wallets may not find funds sent there.",
                                a.receive_gap
                            )
                        } else {
                            "Derive the next receive address. Every payer getting their own keeps \
                             your payments apart on the chain."
                                .to_string()
                        };
                        if ui
                            .add_enabled(enabled, Button::new("New address"))
                            .on_hover_text(hover)
                            .clicked()
                        {
                            self.receive_index.remove(&key);
                            send(
                                cmd_tx,
                                WalletCommand::NewAddress {
                                    file: file.into(),
                                    account: a.id.clone(),
                                    chain: Chain::Receive,
                                },
                            );
                        }
                    });
                });
                if a.receive_gap > GAP_LIMIT {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "⚠ The last {} receive addresses were never used. Wallets that stop \
                             scanning after {GAP_LIMIT} empty addresses won't find funds sent past \
                             them when the words are restored: hand out an unused address again \
                             (below) rather than a new one.",
                            a.receive_gap
                        ))
                        .color(theme::WARN),
                    );
                }
            });
            card(right, "Request a payment", |ui| {
                ui.label(
                    RichText::new(
                        "An amount and a message go into the QR code and the link, so the \
                         payer's wallet fills them in.",
                    )
                    .weak(),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Amount").color(theme::LABEL));
                    ui.add(
                        TextEdit::singleline(&mut self.request_amount)
                            .hint_text("optional")
                            .desired_width(110.0),
                    );
                    ui.label(unit(app));
                    if let Ok(Some(v)) = &amount
                        && let Some(u) = usd(app, *v)
                    {
                        ui.label(RichText::new(format!("≈ {u}")).weak());
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Message").color(theme::LABEL));
                    ui.add(
                        TextEdit::singleline(&mut self.request_message)
                            .hint_text("optional")
                            .desired_width(220.0),
                    );
                });
                if let Err(e) = &amount {
                    ui.label(RichText::new(e).color(theme::ERROR));
                }
                if let Some((_, r)) = &shown
                    && amount.is_ok()
                    && uri != *r
                {
                    ui.add_space(4.0);
                    copy_value_of(ui, &shorten_middle(&uri, 40), &uri, "Copy the payment link");
                }
            });
        });
        ui.add_space(CARD_GAP);
        // Every receive address derived so far, newest first, to hand one out again.
        let mut rows: Vec<&x4kas_core::wallet::AddressRow> = a
            .addresses
            .iter()
            .filter(|x| x.chain == Chain::Receive)
            .collect();
        rows.sort_by_key(|x| std::cmp::Reverse(x.index));
        card(ui, "Receive addresses", |ui| {
            ui.label(
                RichText::new(
                    "Every receive address derived so far, the one on show marked. Use an \
                     earlier one again for a payer who already has it, or an unused one \
                     instead of deriving more.",
                )
                .weak(),
            );
            let current = shown.as_ref().and_then(|(i, _)| *i);
            if rows.is_empty() {
                placeholder(ui, "No receive address derived yet");
                return;
            }
            let row_height = table_row_height(ui);
            let table = page_table(ui, height.min(row_height * 8.5))
                .column(Column::auto().at_least(40.0))
                .column(Column::remainder().at_least(200.0))
                .column(Column::auto().at_least(90.0))
                .column(Column::auto().at_least(50.0))
                .column(Column::auto().at_least(120.0))
                .column(Column::auto().at_least(60.0));
            table_header(table, &["#", "Address", "Balance", "Used", "Label", ""]).body(|body| {
                table_rows(body, row_height, rows.len(), |row| {
                    let r = rows[row.index()];
                    row.col(|ui| {
                        if current == Some(r.index) {
                            ui.label(RichText::new(format!("● {}", r.index)).color(theme::ACCENT))
                                .on_hover_text("On show above");
                        } else {
                            ui.label(r.index.to_string());
                        }
                    });
                    row.col(|ui| address_bare(ui, &r.address));
                    row.col(|ui| {
                        ui.label(address_balance(r));
                    });
                    row.col(|ui| {
                        ui.label(if r.used {
                            RichText::new("yes")
                        } else {
                            RichText::new("no").weak()
                        });
                    });
                    row.col(|ui| {
                        if label_cell(ui, r.label.as_deref()) {
                            self.open_dialog(Dialog::Label {
                                kind: LabelKind::Address,
                                key: r.address.clone(),
                                text: r.label.clone().unwrap_or_default(),
                            });
                        }
                    });
                    row.col(|ui| {
                        if current != Some(r.index) && ui.small_button("Use").clicked() {
                            self.receive_index.insert(key.clone(), r.index);
                        }
                    });
                });
            });
        });
    }

    /// The payment link for the receive address from the request fields, and its amount
    /// (or why it doesn't read); the QR code on show follows it.
    fn payment_uri(&mut self, address: &str) -> (String, Result<Option<u64>, String>) {
        let amount = match self.request_amount.trim() {
            "" => Ok(None),
            t => match parse_kas_to_sompi(t) {
                Some(v) if v > 0 => Ok(Some(v as u64)),
                _ => Err(format!("`{t}` isn't a positive KAS amount")),
            },
        };
        let uri = PaymentUri {
            address: address.to_string(),
            amount: amount.clone().ok().flatten(),
            label: None,
            message: Some(self.request_message.trim().to_string()).filter(|m| !m.is_empty()),
        }
        .to_uri();
        if self.qr.as_ref().is_none_or(|(t, _)| *t != uri) {
            let qr = QrMatrix::encode(&uri).map_err(|e| format!("{e:#}"));
            self.qr = Some((uri.clone(), qr));
        }
        (uri, amount)
    }

    /// Tools › Account details: what the account is (kind, path, keys) and its scans.
    fn details_view(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
    ) {
        card(ui, "Account", |ui| {
            kv_grid(ui, "wallet_account", |ui| {
                kv(ui, "Name", a.display_name());
                kv(ui, "Kind", a.kind_label());
                if let Some(i) = a.account_index {
                    kv(ui, "Derivation path", format!("m/44'/111111'/{i}'"));
                }
                kv(
                    ui,
                    "Addresses derived",
                    format!(
                        "{} receive | {} change",
                        a.addresses
                            .iter()
                            .filter(|r| r.chain == Chain::Receive)
                            .count(),
                        a.addresses
                            .iter()
                            .filter(|r| r.chain == Chain::Change)
                            .count()
                    ),
                );
                // The current address of each chain, with its derivation index.
                let index_of = |addr: &str| {
                    a.addresses
                        .iter()
                        .find(|x| x.address == addr)
                        .map(|x| format!(" #{}", x.index))
                        .unwrap_or_default()
                };
                if let Some(r) = &a.receive_address {
                    kv_with(ui, &format!("Receive address{}", index_of(r)), |ui| {
                        address_bare(ui, r)
                    });
                }
                if let Some(c) = &a.change_address {
                    kv_with(ui, &format!("Change address{}", index_of(c)), |ui| {
                        address_bare(ui, c)
                    });
                }
                for x in &a.xpub {
                    kv_with(ui, "Extended public key", |ui| {
                        if self.show_xpub {
                            copy_value_of(
                                ui,
                                &shorten_middle(x, 40),
                                x,
                                "Copy the xpub (to follow the account watch-only elsewhere)",
                            );
                        } else if ui
                            .small_button("Show")
                            .on_hover_text(
                                "It reveals every address of the account, past and future, to \
                                 whoever sees it; it can't spend",
                            )
                            .clicked()
                        {
                            self.show_xpub = true;
                        }
                    });
                }
                kv(ui, "Id", &a.id);
            });
        });
        ui.add_space(CARD_GAP);
        card(ui, "Rescan", |ui| {
            ui.label(
                RichText::new(
                    "The wallet tracks its addresses as it goes. A scan looks again, for funds \
                     at addresses it hasn't derived yet.",
                )
                .weak(),
            );
            ui.add_space(4.0);
            self.rescan_row(ui, app, cmd_tx, file, a);
        });
    }

    fn rescan_row(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
    ) {
        let busy = app.wallets.busy.get(file).cloned();
        let connected = app
            .wallets
            .open
            .get(file)
            .is_some_and(|w| matches!(w.sync, SyncView::Synced | SyncView::NodeSyncing));
        ui.horizontal(|ui| {
            if ui
                .add_enabled(busy.is_none() && connected, Button::new("Quick rescan"))
                .on_hover_text(
                    "Scan past the last used address of each chain until 8 empty ones in a row",
                )
                .clicked()
            {
                send(
                    cmd_tx,
                    WalletCommand::Rescan {
                        file: file.into(),
                        account: a.id.clone(),
                        window: None,
                        depth: None,
                    },
                );
            }
            ui.separator();
            ui.label(RichText::new("Deep scan to address #").color(theme::LABEL));
            ui.add(
                TextEdit::singleline(&mut self.rescan_depth)
                    .desired_width(60.0)
                    .hint_text("e.g. 200"),
            );
            let depth = self.rescan_depth.trim().parse::<u32>().ok();
            if ui
                .add_enabled(
                    busy.is_none() && connected && depth.is_some(),
                    Button::new("Deep scan"),
                )
                .on_hover_text(
                    "Derive and scan both chains up to this index: for an account another \
                     wallet used with wide gaps between its addresses",
                )
                .clicked()
            {
                send(
                    cmd_tx,
                    WalletCommand::Rescan {
                        file: file.into(),
                        account: a.id.clone(),
                        window: None,
                        depth,
                    },
                );
            }
            if let Some(b) = busy {
                ui.label(RichText::new(b).weak());
            } else if !connected {
                ui.label(RichText::new("needs a node").weak());
            }
        });
    }

    fn addresses(
        &mut self,
        ui: &mut Ui,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
        height: f32,
    ) {
        let rows: Vec<_> = a
            .addresses
            .iter()
            .filter(|r| match self.chain_filter {
                ChainFilter::All => true,
                ChainFilter::Receive => r.chain == Chain::Receive,
                ChainFilter::Change => r.chain == Chain::Change,
            })
            .filter(|r| !self.funded_only || r.balance > 0)
            .collect();
        let current = self.receive_shown(file, a).map(|(_, r)| r);
        card_with_header(
            ui,
            "Addresses",
            self,
            |ui, this| {
                egui::ComboBox::from_id_salt("wallet_chain_filter")
                    .selected_text(match this.chain_filter {
                        ChainFilter::All => "Both chains",
                        ChainFilter::Receive => "Receive",
                        ChainFilter::Change => "Change",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut this.chain_filter,
                            ChainFilter::All,
                            "Both chains",
                        );
                        ui.selectable_value(
                            &mut this.chain_filter,
                            ChainFilter::Receive,
                            "Receive",
                        );
                        ui.selectable_value(&mut this.chain_filter, ChainFilter::Change, "Change");
                    });
                ui.checkbox(&mut this.funded_only, "Funded only");
            },
            |ui, this| {
                ui.horizontal(|ui| {
                    let hd = a.is_hd() || a.watch_only;
                    if ui
                        .add_enabled(hd, Button::new("New receive address"))
                        .clicked()
                    {
                        send(
                            cmd_tx,
                            WalletCommand::NewAddress {
                                file: file.into(),
                                account: a.id.clone(),
                                chain: Chain::Receive,
                            },
                        );
                    }
                    ui.label(RichText::new(format!("{} shown", rows.len())).weak())
                        .on_hover_text("Change addresses are derived by sends as they need them");
                });
                if rows.is_empty() {
                    placeholder(
                        ui,
                        if this.funded_only {
                            "No address holds funds"
                        } else {
                            "No address derived yet"
                        },
                    );
                    return;
                }
                let row_height = table_row_height(ui);
                let table = page_table(ui, height)
                    .column(Column::auto().at_least(70.0))
                    .column(Column::auto().at_least(40.0))
                    .column(Column::remainder().at_least(200.0))
                    .column(Column::auto().at_least(90.0))
                    .column(Column::auto().at_least(40.0))
                    .column(Column::auto().at_least(40.0))
                    .column(Column::auto().at_least(120.0))
                    .column(Column::auto().at_least(24.0));
                table_header(
                    table,
                    &[
                        "Chain", "#", "Address", "Balance", "UTXOs", "Used", "Label", "",
                    ],
                )
                .body(|body| {
                    table_rows(body, row_height, rows.len(), |row| {
                        let r = rows[row.index()];
                        let is_current = current.as_deref() == Some(r.address.as_str());
                        row.col(|ui| {
                            if is_current {
                                ui.label(
                                    RichText::new(format!("● {}", r.chain.label()))
                                        .color(theme::ACCENT),
                                )
                                .on_hover_text("The receive address on show");
                            } else {
                                ui.label(r.chain.label());
                            }
                        });
                        row.col(|ui| {
                            ui.label(r.index.to_string()).on_hover_text(&r.path);
                        });
                        row.col(|ui| address_bare(ui, &r.address));
                        row.col(|ui| {
                            ui.label(address_balance(r));
                        });
                        row.col(|ui| {
                            ui.label(r.utxos.to_string());
                        });
                        row.col(|ui| {
                            if r.used {
                                ui.label("yes");
                            } else {
                                ui.label(RichText::new("no").weak())
                                    .on_hover_text("Never received anything");
                            }
                        });
                        row.col(|ui| {
                            if label_cell(ui, r.label.as_deref()) {
                                this.open_dialog(Dialog::Label {
                                    kind: LabelKind::Address,
                                    key: r.address.clone(),
                                    text: r.label.clone().unwrap_or_default(),
                                });
                            }
                        });
                        row.col(|ui| {
                            ui.menu_button("⋯", |ui| {
                                let outpoints: Vec<Outpoint> = a
                                    .utxos
                                    .iter()
                                    .filter(|u| u.address == r.address)
                                    .map(|u| u.outpoint.clone())
                                    .collect();
                                if ui.button("Copy address").clicked() {
                                    ui.ctx().copy_text(r.address.clone());
                                    ui.close();
                                }
                                if r.chain == Chain::Receive
                                    && ui
                                        .button("Receive here…")
                                        .on_hover_text("Show it on Receive, with its QR code")
                                        .clicked()
                                {
                                    this.receive_index
                                        .insert((file.to_string(), a.id.clone()), r.index);
                                    this.view = View::Receive;
                                    ui.close();
                                }
                                if ui.button("Label…").clicked() {
                                    this.open_dialog(Dialog::Label {
                                        kind: LabelKind::Address,
                                        key: r.address.clone(),
                                        text: r.label.clone().unwrap_or_default(),
                                    });
                                    ui.close();
                                }
                                ui.separator();
                                for (frozen, text) in
                                    [(true, "Freeze its UTXOs"), (false, "Unfreeze its UTXOs")]
                                {
                                    if ui
                                        .add_enabled(!outpoints.is_empty(), Button::new(text))
                                        .clicked()
                                    {
                                        send(
                                            cmd_tx,
                                            WalletCommand::Freeze {
                                                file: file.into(),
                                                account: a.id.clone(),
                                                outpoints: outpoints.clone(),
                                                frozen,
                                            },
                                        );
                                        ui.close();
                                    }
                                }
                                if ui
                                    .add_enabled(!a.watch_only, Button::new("Sign a message…"))
                                    .clicked()
                                {
                                    this.message.address = r.address.clone();
                                    this.view = View::Message;
                                    ui.close();
                                }
                            });
                        });
                    });
                });
            },
        );
    }

    fn utxos(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
        height: f32,
    ) {
        let mut go_send: Option<(String, SendForm)> = None;
        card(ui, "UTXOs", |ui| {
            go_send = self.utxo_controls(ui, app, cmd_tx, file, &[a]);
            if a.utxos_truncated {
                ui.label(RichText::new("Only the newest UTXOs are listed").color(theme::WARN));
            }
            self.utxo_filter_row(ui);
            let shown = shown_utxos(
                a.utxos.iter().map(|u| (a, u)),
                &self.utxo_filter,
                self.utxo_state,
                self.utxo_sort,
            );
            if shown.is_empty() {
                placeholder(
                    ui,
                    if a.utxos.is_empty() {
                        "No UTXOs: the account holds nothing"
                    } else {
                        "No UTXO matches the filter"
                    },
                );
                return;
            }
            self.utxo_table(ui, app, file, &shown, false, height);
            utxo_footer(ui, app, shown.len(), &[a]);
        });
        if let Some((account, form)) = go_send {
            self.start_send((file.to_string(), account), form);
        }
    }

    /// The UTXO toolbar over the accounts shown: the selection's count and amount,
    /// Send ▾ (the selection must lie within one account: a transaction spends one
    /// account's UTXOs), Freeze/Unfreeze, Select spendable and Clear. Returns the
    /// account and form of a send to start.
    fn utxo_controls(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        accounts: &[&AccountView],
    ) -> Option<(String, SendForm)> {
        // Forget selected outpoints that are gone, then take each account's selection.
        let mut picked: Vec<(&AccountView, Vec<Outpoint>)> = Vec::new();
        for a in accounts {
            let present: BTreeSet<&Outpoint> = a.utxos.iter().map(|u| &u.outpoint).collect();
            let key = (file.to_string(), a.id.clone());
            let Some(sel) = self.selection.get_mut(&key) else {
                continue;
            };
            sel.retain(|o| present.contains(o));
            if !sel.is_empty() {
                picked.push((a, sel.iter().cloned().collect()));
            }
        }
        let n: usize = picked.iter().map(|(_, v)| v.len()).sum();
        let selected_total: u64 = picked
            .iter()
            .flat_map(|(a, v)| a.utxos.iter().filter(|u| v.contains(&u.outpoint)))
            .map(|u| u.amount)
            .sum();
        // The one account the selection lies in, if it does.
        let one = (picked.len() == 1).then(|| picked[0].0);
        let mut go_send: Option<(String, SendForm)> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("{n} selected | {}", kas_u(app, selected_total))).color(
                    if n > 0 {
                        theme::TEXT_BRIGHT
                    } else {
                        theme::TEXT
                    },
                ),
            );
            let can_send = one.is_some_and(|a| !a.watch_only);
            ui.add_enabled_ui(can_send, |ui| {
                ui.menu_button("Send ▾", |ui| {
                    let Some(a) = one else {
                        return;
                    };
                    if ui
                        .button("Send exactly these…")
                        .on_hover_text("Open Send with only these as inputs")
                        .clicked()
                    {
                        go_send = Some((
                            a.id.clone(),
                            SendForm {
                                coins: CoinMode::Exactly,
                                open_advanced: Some(true),
                                ..Default::default()
                            },
                        ));
                        ui.close();
                    }
                    if ui
                        .button("Spend these first…")
                        .on_hover_text("Open Send using these first, then automatic selection")
                        .clicked()
                    {
                        go_send = Some((
                            a.id.clone(),
                            SendForm {
                                coins: CoinMode::Prefer,
                                open_advanced: Some(true),
                                ..Default::default()
                            },
                        ));
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .button("Consolidate…")
                        .on_hover_text(
                            "Compound these into one UTXO on the account's change address",
                        )
                        .clicked()
                    {
                        go_send = Some((
                            a.id.clone(),
                            SendForm {
                                consolidate: true,
                                coins: CoinMode::Exactly,
                                ..Default::default()
                            },
                        ));
                        ui.close();
                    }
                })
                .response
                .on_disabled_hover_text(if n == 0 {
                    "Select UTXOs first"
                } else if one.is_none() {
                    "A transaction spends one account's UTXOs: select within one account"
                } else {
                    "A watch-only account can't sign"
                });
            });
            if ui
                .add_enabled(n > 0, Button::new("Freeze"))
                .on_hover_text("Automatic selection won't spend them")
                .clicked()
            {
                for (a, outpoints) in &picked {
                    send(
                        cmd_tx,
                        WalletCommand::Freeze {
                            file: file.into(),
                            account: a.id.clone(),
                            outpoints: outpoints.clone(),
                            frozen: true,
                        },
                    );
                }
            }
            if ui.add_enabled(n > 0, Button::new("Unfreeze")).clicked() {
                for (a, outpoints) in &picked {
                    send(
                        cmd_tx,
                        WalletCommand::Freeze {
                            file: file.into(),
                            account: a.id.clone(),
                            outpoints: outpoints.clone(),
                            frozen: false,
                        },
                    );
                }
            }
            ui.separator();
            if ui
                .small_button("Select spendable")
                .on_hover_text("Every mature UTXO that isn't frozen")
                .clicked()
            {
                for a in accounts {
                    let sel = self
                        .selection
                        .entry((file.to_string(), a.id.clone()))
                        .or_default();
                    for u in a
                        .utxos
                        .iter()
                        .filter(|u| u.state == UtxoState::Mature && !u.frozen)
                    {
                        sel.insert(u.outpoint.clone());
                    }
                }
            }
            if ui
                .add_enabled(n > 0, Button::new("Clear").small())
                .clicked()
            {
                for a in accounts {
                    if let Some(sel) = self.selection.get_mut(&(file.to_string(), a.id.clone())) {
                        sel.clear();
                    }
                }
            }
        });
        go_send
    }

    /// The UTXO list's filter, state and order fields.
    fn utxo_filter_row(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.utxo_filter)
                    .hint_text("filter: address, outpoint or label")
                    .desired_width(260.0),
            );
            egui::ComboBox::from_id_salt("wallet_utxo_state")
                .selected_text(self.utxo_state.map_or("Any state", |s| s.label()))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.utxo_state, None, "Any state");
                    for st in [
                        UtxoState::Mature,
                        UtxoState::Pending,
                        UtxoState::Stasis,
                        UtxoState::Spending,
                    ] {
                        ui.selectable_value(&mut self.utxo_state, Some(st), st.label());
                    }
                });
            egui::ComboBox::from_id_salt("wallet_utxo_sort")
                .selected_text(self.utxo_sort.label())
                .show_ui(ui, |ui| {
                    for o in UtxoSort::ALL {
                        ui.selectable_value(&mut self.utxo_sort, o, o.label());
                    }
                });
        });
    }

    /// The UTXO table: a checkbox (or a row click) selects, each row with its account
    /// across the wallet (`with_account`, which leaves out the label column to fit).
    fn utxo_table(
        &mut self,
        ui: &mut Ui,
        app: &App,
        file: &str,
        rows: &[(&AccountView, &UtxoRow)],
        with_account: bool,
        height: f32,
    ) {
        let daa = app.wallets.open.get(file).and_then(|w| w.daa_score);
        let with_usd = price(app).is_some();
        let with_label = !with_account;
        let row_height = table_row_height(ui);
        // Fixed-width id columns: the ids are fitted to them, so the row never
        // outgrows the card.
        let mut table = page_table(ui, height).column(Column::auto().at_least(24.0));
        if with_account {
            table = table.column(Column::exact(110.0).clip(true));
        }
        let mut table = table
            .column(Column::exact(if with_account { 170.0 } else { 200.0 }))
            .column(Column::remainder().at_least(if with_account { 120.0 } else { 160.0 }))
            .column(Column::auto().at_least(70.0))
            .column(Column::auto().at_least(90.0));
        if with_usd {
            table = table.column(Column::auto().at_least(70.0));
        }
        let mut table = table
            .column(Column::auto().at_least(60.0))
            .column(Column::auto().at_least(80.0));
        if with_label {
            table = table.column(Column::auto().at_least(80.0));
        }
        let mut titles = vec![""];
        if with_account {
            titles.push("Account");
        }
        titles.extend(["Outpoint", "Address", "Chain", "Amount"]);
        if with_usd {
            titles.push("USD");
        }
        titles.extend(["Age", "State"]);
        if with_label {
            titles.push("Label");
        }
        let mut toggles: Vec<(String, Outpoint, bool)> = Vec::new();
        let mut edit_label: Option<(String, Option<String>)> = None;
        let selection = &self.selection;
        table_header(table, &titles).body(|body| {
            table_rows(body, row_height, rows.len(), |row| {
                let (a, u) = rows[row.index()];
                let mut on = selection
                    .get(&(file.to_string(), a.id.clone()))
                    .is_some_and(|s| s.contains(&u.outpoint));
                let before = on;
                row.col(|ui| {
                    ui.checkbox(&mut on, "");
                });
                if with_account {
                    row.col(|ui| {
                        ui.label(account_title(a));
                    });
                }
                row.col(|ui| {
                    transaction_id(ui, &u.outpoint.txid);
                    ui.label(RichText::new(format!(":{}", u.outpoint.index)).weak());
                });
                // The account's own address: no label chip (it would name the account).
                row.col(|ui| address_bare(ui, &u.address));
                row.col(|ui| {
                    ui.label(
                        u.chain
                            .map(|(c, i)| format!("{} {i}", c.label()))
                            .unwrap_or_else(|| "—".into()),
                    );
                });
                row.col(|ui| {
                    ui.label(kas(u.amount));
                });
                if with_usd {
                    row.col(|ui| {
                        ui.label(RichText::new(usd(app, u.amount).unwrap_or("—".into())).weak());
                    });
                }
                row.col(|ui| {
                    match daa.map(|d| d.saturating_sub(u.block_daa_score)) {
                        Some(c) => ui.label(age_text(c)).on_hover_text(format!(
                            "{} confirmations (DAA score {})",
                            format_number(c),
                            format_number(u.block_daa_score)
                        )),
                        None => ui.label(
                            RichText::new(format!("DAA {}", format_number(u.block_daa_score)))
                                .weak(),
                        ),
                    };
                });
                row.col(|ui| {
                    let (text, color) = match u.state {
                        UtxoState::Mature => ("mature", theme::OK),
                        UtxoState::Pending => ("pending", theme::WARN),
                        UtxoState::Stasis => ("stasis", theme::WARN),
                        UtxoState::Spending => ("spending", theme::TEXT_DIM),
                    };
                    ui.label(RichText::new(text).color(color));
                    if u.frozen {
                        ui.label(RichText::new("❄").color(theme::ACCENT))
                            .on_hover_text("Frozen: automatic selection skips it");
                    }
                    if u.is_coinbase {
                        ui.label(RichText::new("cb").weak())
                            .on_hover_text("A coinbase output (mined)");
                    }
                });
                if with_label {
                    row.col(|ui| {
                        if label_cell(ui, u.label.as_deref()) {
                            edit_label = Some((u.outpoint.to_string(), u.label.clone()));
                        }
                    });
                }
                // A click anywhere else on the row toggles it too.
                if row.response().clicked() && on == before {
                    on = !on;
                }
                if on != before {
                    toggles.push((a.id.clone(), u.outpoint.clone(), on));
                }
            });
        });
        for (account, outpoint, on) in toggles {
            let sel = self
                .selection
                .entry((file.to_string(), account))
                .or_default();
            if on {
                sel.insert(outpoint);
            } else {
                sel.remove(&outpoint);
            }
        }
        if let Some((key, text)) = edit_label {
            self.open_dialog(Dialog::Label {
                kind: LabelKind::Output,
                key,
                text: text.unwrap_or_default(),
            });
        }
    }

    /// Open Send for an account with a form set up (by the UTXOs view).
    fn start_send(&mut self, key: (String, String), form: SendForm) {
        self.send = form;
        self.send_for = Some(key);
        self.view = View::Send;
    }

    fn send_view(
        &mut self,
        ui: &mut Ui,
        app_mut: &mut App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
        wallet: &OpenWalletView,
    ) {
        // Read-only until the end: "New send" and "Try again" then clear the status.
        let app: &App = app_mut;
        let mut clear_status = false;
        let status_key = (file.to_string(), a.id.clone());
        // The other accounts a transfer can go to, by name, with their receive address.
        let siblings: Vec<(String, String)> = wallet
            .accounts
            .iter()
            .filter(|x| x.id != a.id)
            .filter_map(|x| x.receive_address.clone().map(|r| (x.display_name(), r)))
            .collect();
        let now = ui.input(|i| i.time);
        if self.fee_rates_at.is_none_or(|t| now - t > FEE_RATES_EVERY) {
            self.fee_rates_at = Some(now);
            send(cmd_tx, WalletCommand::FeeRates);
        }
        // The form belongs to one account: another on show starts afresh, so a draft
        // filled for one account is never sent from another.
        let key = (file.to_string(), a.id.clone());
        if self.send_for.as_ref() != Some(&key) {
            self.send = SendForm::default();
            self.send_for = Some(key);
        }
        if self.send.outputs.is_empty() {
            self.send.outputs.push((String::new(), String::new()));
        }
        let network = app
            .wallets
            .open
            .get(file)
            .map(|w| w.network.clone())
            .unwrap_or_default();
        let selection: Vec<Outpoint> = self
            .selection
            .get(&(file.to_string(), a.id.clone()))
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        let selected_total: u64 = a
            .utxos
            .iter()
            .filter(|u| selection.contains(&u.outpoint))
            .map(|u| u.amount)
            .sum();
        let before = form_key(&self.send);
        let mut errors = FormErrors::default();
        self.take_payment_links(app, &mut errors);
        self.validate_outputs(app, &network, &mut errors);
        let price = price(app).unwrap_or(0.0);
        let to_hint = format!("{}… address or payment link", address_prefix(&network));

        card(ui, "Send", |ui| {
            if a.watch_only {
                ui.label(
                    RichText::new(
                        "A watch-only account can't sign: make an unsigned PSKB here, sign it on \
                         the machine with the key, and broadcast it from Offline signing.",
                    )
                    .color(theme::WARN),
                );
            }
            if self.send.consolidate {
                // Consolidation is started from the UTXOs view; here it only shows itself.
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Consolidating {} selected UTXOs ({}) into one on this account's \
                             change address.",
                            selection.len(),
                            kas_u(app, selected_total)
                        ))
                        .color(theme::TEXT_BRIGHT),
                    );
                    if ui.small_button("Cancel").clicked() {
                        self.send = SendForm::default();
                    }
                });
                if selection.is_empty() {
                    errors
                        .general
                        .push("Nothing is selected: pick the UTXOs to consolidate on UTXOs".into());
                }
            } else {
                let multiple = self.send.outputs.len() > 1;
                let mut remove = None;
                let n = self.send.outputs.len();
                for i in 0..n {
                    let (to, amount) = &mut self.send.outputs[i];
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("To").color(theme::LABEL));
                        ui.add(
                            TextEdit::singleline(to)
                                .hint_text(to_hint.as_str())
                                .desired_width(400.0),
                        );
                        ui.add_enabled_ui(!siblings.is_empty(), |ui| {
                            ui.menu_button("▾", |ui| {
                                ui.label(RichText::new("An account of this wallet").weak());
                                for (name, address) in &siblings {
                                    if ui
                                        .button(name)
                                        .on_hover_text(format!("Its receive address: {address}"))
                                        .clicked()
                                    {
                                        *to = address.clone();
                                        ui.close();
                                    }
                                }
                            })
                            .response
                            .on_hover_text("Pay another account of this wallet")
                            .on_disabled_hover_text("This wallet has no other account");
                        });
                        ui.label(RichText::new("Amount").color(theme::LABEL));
                        let max = self.send.max && !multiple;
                        ui.add_enabled(
                            !max,
                            TextEdit::singleline(amount)
                                .hint_text(if self.send.usd { "USD" } else { unit(app) })
                                .desired_width(120.0),
                        );
                        if max {
                            ui.label(RichText::new("everything, minus the fees").weak());
                        } else if !amount.trim().is_empty() {
                            let unit = amount_unit(app, self.send.usd);
                            let sompi = parse_send_amount(amount, unit).ok();
                            let other = if self.send.usd {
                                sompi.map(|s| format!("≈ {}", kas_u(app, s)))
                            } else {
                                sompi.and_then(|v| usd(app, v)).map(|u| format!("≈ {u}"))
                            };
                            if let Some(o) = other {
                                ui.label(RichText::new(o).weak());
                            }
                        }
                        if multiple
                            && ui
                                .small_button("−")
                                .on_hover_text("Remove this output")
                                .clicked()
                        {
                            remove = Some(i);
                        }
                    });
                    if let Some(e) = errors.outputs.get(&i) {
                        ui.indent(("send_err", i), |ui| {
                            ui.label(RichText::new(e).color(theme::ERROR));
                        });
                    }
                    if let Some(note) = self.send.link_notes.get(&i) {
                        ui.indent(("send_note", i), |ui| {
                            ui.label(RichText::new(note).weak());
                        });
                    }
                }
                if let Some(i) = remove {
                    self.send.outputs.remove(i);
                    self.send.link_notes.clear();
                }
                ui.horizontal(|ui| {
                    if ui.small_button("+ Output").clicked() {
                        self.send.outputs.push((String::new(), String::new()));
                        self.send.max = false;
                    }
                    ui.add_enabled_ui(self.send.outputs.len() == 1, |ui| {
                        ui.checkbox(&mut self.send.max, "Max")
                            .on_hover_text("Everything the inputs hold, minus the fees")
                            .on_disabled_hover_text("Only a single output can take everything");
                    });
                    ui.add_enabled_ui(price > 0.0, |ui| {
                        let toggled = ui
                            .checkbox(&mut self.send.usd, "Amounts in USD")
                            .on_hover_text(
                                "Type the amounts in dollars: converted at CoinGecko's price, \
                                 which moves until you send",
                            )
                            .on_disabled_hover_text(if is_mainnet(&wallet_network(app)) {
                                "Waiting for the market price"
                            } else {
                                "A test network's coin has no price"
                            })
                            .changed();
                        // What was typed keeps its worth: the figures are converted,
                        // never reread in the other unit.
                        if toggled {
                            for (_, amount) in &mut self.send.outputs {
                                let typed = amount.trim();
                                if typed.is_empty() {
                                    continue;
                                }
                                // Each read as the form reads it in that unit (`$20`,
                                // `1,000`), so nothing it took as dollars stays behind.
                                let converted = if self.send.usd {
                                    parse_send_amount(typed, AmountUnit::Kas)
                                        .ok()
                                        .map(|s| format!("{:.2}", sompi_to_usd(s, price)))
                                } else {
                                    parse_send_amount(typed, AmountUnit::Usd(Some(price)))
                                        .ok()
                                        .map(kas)
                                };
                                // One that doesn't convert is cleared: the same digits
                                // must never be read in the other unit.
                                *amount = converted.unwrap_or_default();
                            }
                        }
                    });
                    if self.send.usd && price > 0.0 {
                        ui.label(
                            RichText::new(format!("1 {} = {}", unit(app), format_usd_exact(price)))
                                .weak(),
                        );
                    }
                });
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Fee").color(theme::LABEL));
                let rates = app.wallets.fee_rates;
                for (level, name, rate, secs) in [
                    (
                        FeeChoice::Low,
                        "Low",
                        rates.map(|r| r.low),
                        rates.and_then(|r| r.low_seconds),
                    ),
                    (
                        FeeChoice::Normal,
                        "Normal",
                        rates.map(|r| r.normal),
                        rates.and_then(|r| r.normal_seconds),
                    ),
                    (
                        FeeChoice::Priority,
                        "Priority",
                        rates.map(|r| r.priority),
                        rates.and_then(|r| r.priority_seconds),
                    ),
                ] {
                    let text = match secs {
                        Some(s) => format!("{name} ({})", eta(s)),
                        None => name.to_string(),
                    };
                    let r = ui.radio_value(&mut self.send.fee, level, text);
                    if let Some(rate) = rate {
                        r.on_hover_text(format!(
                            "{rate:.2} sompi per gram of mass, the node's estimate for this \
                             inclusion time"
                        ));
                    }
                }
                ui.radio_value(&mut self.send.fee, FeeChoice::Custom, "Custom");
                if self.send.fee == FeeChoice::Custom {
                    ui.add(
                        TextEdit::singleline(&mut self.send.custom_rate)
                            .hint_text("rate")
                            .desired_width(70.0),
                    )
                    .on_hover_text(format!("Sompi per gram of mass, from 1 to {MAX_FEE_RATE}"));
                    ui.label(RichText::new("sompi/gram").weak());
                    let typed = self.send.custom_rate.trim();
                    let bad = !typed.is_empty()
                        && !typed
                            .parse::<f64>()
                            .is_ok_and(|r| r.is_finite() && (1.0..=MAX_FEE_RATE).contains(&r));
                    if bad {
                        ui.label(
                            RichText::new(format!("a number from 1 to {MAX_FEE_RATE}"))
                                .color(theme::ERROR),
                        );
                    }
                }
            });
            ui.add_space(4.0);
            // Coin control, the priority fee and the payload: for those who know them.
            let advanced_summary = {
                let mut parts = Vec::new();
                match self.send.coins {
                    CoinMode::Auto => {}
                    CoinMode::Exactly => {
                        parts.push(format!("exactly the {} selected UTXOs", selection.len()))
                    }
                    CoinMode::Prefer => {
                        parts.push(format!("the {} selected UTXOs first", selection.len()))
                    }
                }
                if !self.send.priority_fee.trim().is_empty() {
                    parts.push(format!("extra fee {}", self.send.priority_fee.trim()));
                }
                if !self.send.payload.is_empty() {
                    parts.push("a payload".to_string());
                }
                if parts.is_empty() {
                    "Advanced".to_string()
                } else {
                    format!("Advanced: {}", parts.join(", "))
                }
            };
            egui::CollapsingHeader::new(RichText::new(advanced_summary).color(theme::LABEL))
                .id_salt("send_advanced")
                .open(self.send.open_advanced.take())
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Inputs").color(theme::LABEL));
                        ui.radio_value(&mut self.send.coins, CoinMode::Auto, "Automatic")
                            .on_hover_text(
                                "The SDK picks from the spendable UTXOs that aren't frozen",
                            );
                        ui.add_enabled_ui(!selection.is_empty(), |ui| {
                            ui.radio_value(
                                &mut self.send.coins,
                                CoinMode::Exactly,
                                "Exactly the selected",
                            )
                            .on_hover_text("Only the UTXOs selected on UTXOs (frozen ones too)")
                            .on_disabled_hover_text("Select UTXOs on the UTXOs view first");
                            ui.radio_value(
                                &mut self.send.coins,
                                CoinMode::Prefer,
                                "Selected first",
                            )
                            .on_hover_text(
                                "The selected UTXOs, then automatic selection over the rest",
                            )
                            .on_disabled_hover_text("Select UTXOs on the UTXOs view first");
                        });
                        if ui
                            .link(format!(
                                "{} selected ({})",
                                selection.len(),
                                kas_u(app, selected_total)
                            ))
                            .on_hover_text("Pick UTXOs")
                            .clicked()
                        {
                            self.view = View::Utxos;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Extra fee").color(theme::LABEL));
                        ui.add(
                            TextEdit::singleline(&mut self.send.priority_fee)
                                .hint_text(format!("0 {}", unit(app)))
                                .desired_width(100.0),
                        )
                        .on_hover_text(
                            "A fixed amount added to the fees on top of the rate (the node calls \
                             it a priority fee); not the Priority fee level above",
                        );
                        let typed = self.send.priority_fee.trim();
                        if !typed.is_empty() && !parse_kas_to_sompi(typed).is_some_and(|v| v >= 0) {
                            ui.label(
                                RichText::new(format!("not a {} amount", unit(app)))
                                    .color(theme::ERROR),
                            );
                        }
                        ui.label(RichText::new("Payload").color(theme::LABEL));
                        ui.add(
                            TextEdit::singleline(&mut self.send.payload)
                                .hint_text("optional text")
                                .desired_width(220.0),
                        )
                        .on_hover_text("Text written into the transaction, public forever");
                    });
                });
            if selection.is_empty() && self.send.coins != CoinMode::Auto {
                self.send.coins = CoinMode::Auto;
                ui.label(
                    RichText::new("The selection emptied: inputs are picked automatically again")
                        .weak(),
                );
            }
        });

        // The draft and its estimate.
        let draft = self.draft(app, a, &selection, &mut errors);
        let after = form_key(&self.send);
        if before != after {
            self.send.changed_at = now;
        }
        // A send's outcome stays until the user edits the form. The draft also changes
        // by itself (the USD price under "Amounts in USD", the node's fee estimate under
        // a fee level), and an estimate for that would put a fresh preview with "Review
        // and send…" over "Sent", for a payment that already went out.
        let settled = after == self.send.estimated_form
            && self.send.estimated.as_ref().is_some_and(|(f, _)| f == file)
            && matches!(
                app.wallets.send.get(&status_key),
                Some(
                    SendStatus::Sent { .. } | SendStatus::PartlySent { .. } | SendStatus::Failed(_)
                )
            );
        if let Some(d) = &draft {
            let stale = !settled
                && self
                    .send
                    .estimated
                    .as_ref()
                    .is_none_or(|(f, e)| f != file || e != d);
            let sending = matches!(
                app.wallets.send.get(&status_key),
                Some(SendStatus::Sending { .. })
            );
            if stale && !sending && now - self.send.changed_at > ESTIMATE_DEBOUNCE {
                self.estimate_generation += 1;
                self.send.estimated = Some((file.to_string(), d.clone()));
                self.send.estimated_form = after.clone();
                send(
                    cmd_tx,
                    WalletCommand::Estimate {
                        file: file.into(),
                        draft: d.clone(),
                        generation: self.estimate_generation,
                    },
                );
            } else if stale {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(200));
            }
        }
        ui.add_space(CARD_GAP);
        let status = app
            .wallets
            .send
            .get(&status_key)
            .cloned()
            .unwrap_or_default();
        let mut review: Option<SendPreview> = None;
        let mut make_pskb: Option<SendPreview> = None;
        card(ui, "Preview", |ui| {
            for e in &errors.general {
                ui.label(RichText::new(e).color(theme::ERROR));
            }
            let fresh = settled
                || draft.as_ref().is_some_and(|d| {
                    self.send
                        .estimated
                        .as_ref()
                        .is_some_and(|(f, e)| f == file && e == d)
                });
            // A preview counts only for the very draft it was made for (it carries it):
            // never one that answers an earlier draft while the new estimate is on its way.
            let current = draft.is_some() && fresh;
            match &status {
                SendStatus::Estimated(p) if current && p.draft == draft => {
                    let spent = if self.send.consolidate {
                        p.fees
                    } else {
                        p.amount.saturating_add(p.fees)
                    };
                    kv_grid(ui, "wallet_preview", |ui| {
                        if !self.send.consolidate {
                            kv(ui, "Amount", kas_usd(app, p.amount));
                        }
                        kv(ui, "Fees", kas_usd(app, p.fees));
                        kv(ui, "Total", kas_usd(app, spent));
                        if let Some(b) = a.balance {
                            kv(
                                ui,
                                "Balance after",
                                kas_usd(app, b.mature.saturating_sub(spent)),
                            );
                        }
                        kv(ui, "Inputs", plural(p.utxos, "UTXO"));
                        kv_with(ui, "Mass", |ui| {
                            ui.label(format!("{} grams", format_number(p.mass)))
                                .on_hover_text("The transaction's size as the fee counts it");
                        });
                        if let Some(t) = p.selected_total {
                            kv(ui, "Selected inputs hold", kas_u(app, t));
                        }
                    });
                    if p.is_batch() {
                        ui.label(RichText::new(format!(
                            "{} transactions: the inputs are compounded first, then the payment is sent.",
                            p.transactions
                        )).color(theme::WARN));
                    }
                    warnings_list(ui, &p.warnings);
                    if let Some(r) = &p.privacy {
                        ui.add_space(4.0);
                        ui.label(RichText::new("Privacy").color(theme::LABEL));
                        privacy_lines(ui, r);
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if !a.watch_only && ui.add(primary_button("Review and send…")).clicked() {
                            review = Some((**p).clone());
                        }
                        let pskb = if a.watch_only {
                            ui.add(primary_button("Create unsigned PSKB"))
                        } else {
                            ui.button("Create unsigned PSKB")
                        };
                        if pskb
                            .on_hover_text(
                                "The transactions unsigned, to sign on another machine \
                                 (Offline signing)",
                            )
                            .clicked()
                        {
                            make_pskb = Some((**p).clone());
                        }
                    });
                }
                SendStatus::EstimateFailed(e) if fresh => {
                    ui.label(RichText::new(e).color(theme::ERROR));
                }
                SendStatus::Estimating => placeholder(ui, "Estimating…"),
                SendStatus::Sending { submitted } => {
                    ui.label(format!("Sending… {submitted} transaction(s) submitted"));
                }
                // A send's outcome shows for the form as it was sent; once it is edited
                // (or reset), the new draft's estimate takes over.
                SendStatus::Sent {
                    txids,
                    fees,
                    amount,
                } if fresh || draft.is_none() => {
                    ui.label(
                        RichText::new(format!(
                            "Sent {}, fees {}",
                            kas_u(app, *amount),
                            kas_u(app, *fees)
                        ))
                        .color(theme::OK),
                    );
                    for t in txids {
                        transaction_id(ui, t);
                    }
                    if ui.button("New send").clicked() {
                        self.send = SendForm::default();
                        clear_status = true;
                    }
                }
                SendStatus::Failed(e) if fresh || draft.is_none() => {
                    ui.label(RichText::new(format!("The send failed: {e}")).color(theme::ERROR));
                    if ui
                        .button("Try again")
                        .on_hover_text("Estimate the send again, then review it")
                        .clicked()
                    {
                        self.send.estimated = None;
                        clear_status = true;
                    }
                }
                SendStatus::PartlySent { txids, error } if fresh || draft.is_none() => {
                    ui.label(
                        RichText::new(format!(
                            "The send stopped partway: {} transaction(s) went out, the rest \
                             didn't. {error}",
                            txids.len()
                        ))
                        .color(theme::ERROR),
                    );
                    for t in txids {
                        transaction_id(ui, t);
                    }
                    ui.label(
                        RichText::new(
                            "Those moved funds within the account only. Check the history, \
                             then send again.",
                        )
                        .weak(),
                    );
                    if ui.button("New send").clicked() {
                        self.send = SendForm::default();
                        clear_status = true;
                    }
                }
                _ if draft.is_none() && errors.general.is_empty() && errors.outputs.is_empty() => {
                    placeholder(ui, "Fill in a destination and an amount")
                }
                _ if draft.is_none() => {}
                _ => placeholder(ui, "Estimating…"),
            }
        });
        if clear_status {
            app_mut.wallets.send.remove(&status_key);
        }
        let app: &App = app_mut;
        if let Some(preview) = make_pskb
            && let Some(d) = &draft
        {
            let request = self.next_request();
            self.offline.request = Some(request);
            self.offline.text.clear();
            send(
                cmd_tx,
                WalletCommand::PskbCreate {
                    request,
                    file: file.into(),
                    draft: d.clone(),
                    preview,
                },
            );
            self.view = View::Offline;
        }
        if let Some(preview) = review
            && let Some(d) = draft
        {
            let needs_passphrase = needs_passphrase(app, file, a);
            self.open_dialog(Dialog::ConfirmSend {
                file: file.to_string(),
                draft: d,
                preview: Box::new(preview),
                password: Pw::default(),
                passphrase: Pw::default(),
                needs_passphrase,
                usd_rate: (self.send.usd && price > 0.0).then_some(price),
                submitted: false,
                fee_level: match self.send.fee {
                    FeeChoice::Low => "Low",
                    FeeChoice::Normal => "Normal",
                    FeeChoice::Priority => "Priority",
                    FeeChoice::Custom => "Custom",
                },
            });
        }
    }

    /// A payment link pasted into an output fills its address and, when it has one, the
    /// amount (in KAS, so not while amounts are typed in USD: the link stays as pasted
    /// until that's turned off); its label and message are kept to show under the row.
    fn take_payment_links(&mut self, app: &App, errors: &mut FormErrors) {
        let _ = app;
        let mut link_amount = false;
        for (i, (to, amount)) in self.send.outputs.iter_mut().enumerate() {
            if !to.contains('?') {
                continue;
            }
            match PaymentUri::parse(to) {
                Ok(uri) if uri.amount.is_some() && self.send.usd => {
                    errors.outputs.insert(
                        i,
                        "The payment link names its amount in KAS: turn off \"Amounts in USD\" \
                         to use it"
                            .into(),
                    );
                }
                Ok(uri) => {
                    *to = uri.address;
                    if let Some(v) = uri.amount {
                        *amount = kas(v);
                        link_amount = true;
                    }
                    let note: Vec<String> = [uri.label, uri.message]
                        .into_iter()
                        .flatten()
                        .filter(|t| !t.trim().is_empty())
                        .collect();
                    if !note.is_empty() {
                        self.send
                            .link_notes
                            .insert(i, format!("From the payment link: {}", note.join(" — ")));
                    }
                }
                Err(e) => {
                    errors.outputs.insert(i, format!("{e:#}"));
                }
            }
        }
        // A link's amount is what it asks for: never "everything".
        if link_amount {
            self.send.max = false;
        }
    }

    /// Check every output's address and amount, each error under its row.
    fn validate_outputs(&self, app: &App, network: &str, errors: &mut FormErrors) {
        if self.send.consolidate {
            return;
        }
        let max = self.send.max && self.send.outputs.len() == 1;
        let unit = amount_unit(app, self.send.usd);
        for (i, (to, amount)) in self.send.outputs.iter().enumerate() {
            if errors.outputs.contains_key(&i) {
                continue;
            }
            if !to.trim().is_empty()
                && !to.contains('?')
                && let Err(e) = validate_address(to, network)
            {
                errors.outputs.insert(i, e.to_string());
                continue;
            }
            if !max
                && !amount.trim().is_empty()
                && let Err(e) = parse_send_amount(amount, unit)
            {
                errors.outputs.insert(i, e.to_string());
            }
        }
    }

    /// The form as a draft, or `None` while incomplete or failing to read (the reasons in
    /// `errors`).
    fn draft(
        &self,
        app: &App,
        a: &AccountView,
        selection: &[Outpoint],
        errors: &mut FormErrors,
    ) -> Option<SendDraft> {
        let f = &self.send;
        let fee_rate = match f.fee {
            FeeChoice::Custom => match f.custom_rate.trim() {
                "" => None,
                s => match s.parse::<f64>() {
                    Ok(r) if r.is_finite() && (1.0..=MAX_FEE_RATE).contains(&r) => Some(r),
                    _ => {
                        errors.general.push(format!(
                            "The custom fee rate must be a number from 1 to {MAX_FEE_RATE}"
                        ));
                        return None;
                    }
                },
            },
            // A level picked is that level's rate, never the minimum in its place.
            level => match app.wallets.fee_rates {
                Some(r) => Some(match level {
                    FeeChoice::Low => r.low,
                    FeeChoice::Priority => r.priority,
                    _ => r.normal,
                }),
                None => {
                    errors
                        .general
                        .push("Waiting for the node's fee estimate".into());
                    return None;
                }
            },
        };
        let priority_fee = match f.priority_fee.trim() {
            "" => 0,
            s => match parse_kas_to_sompi(s) {
                Some(v) if v >= 0 => v as u64,
                _ => {
                    errors
                        .general
                        .push(format!("The extra fee isn't a {} amount", unit(app)));
                    return None;
                }
            },
        };
        if !errors.outputs.is_empty() {
            return None;
        }
        let coins = match f.coins {
            CoinMode::Auto => CoinControl::Auto,
            CoinMode::Exactly => CoinControl::Exactly(selection.to_vec()),
            CoinMode::Prefer => CoinControl::Prefer(selection.to_vec()),
        };
        let target = if f.consolidate {
            if selection.is_empty() {
                return None;
            }
            SendTarget::Consolidate
        } else if f.max && f.outputs.len() == 1 {
            let to = f.outputs[0].0.trim();
            if to.is_empty() {
                return None;
            }
            SendTarget::Max(to.to_string())
        } else {
            let mut outputs = Vec::new();
            let unit = amount_unit(app, f.usd);
            for (to, amount) in &f.outputs {
                if to.trim().is_empty() || amount.trim().is_empty() {
                    return None;
                }
                let v = parse_send_amount(amount, unit).ok()?;
                outputs.push((to.trim().to_string(), v));
            }
            SendTarget::Outputs(outputs)
        };
        let payload = (!f.payload.is_empty()).then(|| f.payload.as_bytes().to_vec());
        Some(SendDraft {
            account: a.id.clone(),
            target,
            fee_rate,
            priority_fee,
            payload,
            coins,
        })
    }

    fn history(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
        height: f32,
    ) {
        let page = self.ensure_history(app, cmd_tx, file, a);
        let h = self.history_rows(&[(a, &page)], false);
        card_with_header(
            ui,
            "History",
            self,
            |ui, this| {
                ui.add(
                    TextEdit::singleline(&mut this.history_filter)
                        .hint_text("filter: label, address, txid")
                        .desired_width(200.0),
                );
                ui.checkbox(&mut this.history_all, "Show all records")
                    .on_hover_text(
                        "Change outputs and consolidation steps too: the wallet's own \
                         bookkeeping, hidden by default",
                    );
                if ui
                    .small_button("Export CSV")
                    .on_hover_text("The whole history, with labels, under ~/.x4kas/exports/")
                    .clicked()
                {
                    send(
                        cmd_tx,
                        WalletCommand::ExportHistory {
                            file: file.into(),
                            account: a.id.clone(),
                        },
                    );
                }
                if ui.small_button("⟳").on_hover_text("Reload").clicked() {
                    send(
                        cmd_tx,
                        WalletCommand::History {
                            file: file.into(),
                            account: a.id.clone(),
                            start: 0,
                            count: HISTORY_PAGE,
                        },
                    );
                }
            },
            |ui, this| {
                if !this.history_body(ui, app, file, &h, false, height) {
                    return;
                }
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} of {} records shown", h.rows.len(), page.total))
                            .weak(),
                    );
                    if h.hidden > 0 && !this.history_all {
                        ui.label(
                            RichText::new(format!(
                                "| {} change and consolidation records hidden",
                                h.hidden
                            ))
                            .weak(),
                        );
                    }
                    if page.loading {
                        ui.label(RichText::new("loading…").weak());
                    } else if (page.rows.len() as u64) < page.total
                        && ui.button("Load older").clicked()
                    {
                        send(
                            cmd_tx,
                            WalletCommand::History {
                                file: file.into(),
                                account: a.id.clone(),
                                start: page.rows.len() as u64,
                                count: HISTORY_PAGE,
                            },
                        );
                    }
                });
            },
        );
    }

    /// The rows a history table shows of the pages given, each with its account:
    /// filtered by the view's text (the account's name too, across the wallet) and
    /// "Show all records", merged newest first when there are several pages.
    fn history_rows<'a>(
        &self,
        pages: &[(&'a AccountView, &'a HistoryPage)],
        with_account: bool,
    ) -> HistoryRows<'a> {
        let needle = self.history_filter.trim().to_lowercase();
        let mut h = HistoryRows::default();
        for (a, page) in pages {
            h.own.extend(a.addresses.iter().map(|x| x.address.as_str()));
            h.total += page.total;
            h.loading |= page.loading;
            if let Some(e) = &page.error {
                h.errors.push(e.clone());
            }
            h.hidden += page
                .rows
                .iter()
                .filter(|r| hidden_by_default(r.kind))
                .count();
            let title = account_title(a).to_lowercase();
            h.rows.extend(
                page.rows
                    .iter()
                    .filter(|r| self.history_all || !hidden_by_default(r.kind))
                    .filter(|r| {
                        needle.is_empty()
                            || r.txid.contains(&needle)
                            || kind_text(r.kind).0.to_lowercase().contains(&needle)
                            || (with_account && title.contains(&needle))
                            || r.label
                                .as_ref()
                                .is_some_and(|l| l.to_lowercase().contains(&needle))
                            || r.addresses
                                .iter()
                                .any(|x| x.to_lowercase().contains(&needle))
                    })
                    .map(|r| (*a, r)),
            );
        }
        if pages.len() > 1 {
            h.rows.sort_by(|x, y| {
                y.1.time_ms
                    .cmp(&x.1.time_ms)
                    .then(y.1.block_daa_score.cmp(&x.1.block_daa_score))
            });
        }
        h
    }

    /// The history table (or its empty state: returns whether rows were drawn), each
    /// row with its account across the wallet (`with_account`, which leaves out the
    /// label column to fit; the ⋯ menu still labels).
    fn history_body(
        &mut self,
        ui: &mut Ui,
        app: &App,
        file: &str,
        h: &HistoryRows<'_>,
        with_account: bool,
        height: f32,
    ) -> bool {
        for e in &h.errors {
            ui.label(RichText::new(e).color(theme::ERROR));
        }
        if h.rows.is_empty() {
            placeholder(
                ui,
                if h.loading {
                    "Loading…"
                } else if h.total == 0 {
                    "No transactions yet"
                } else {
                    "No record matches the filter"
                },
            );
            return false;
        }
        let with_usd = price(app).is_some();
        let with_label = !with_account;
        let daa = app.wallets.open.get(file).and_then(|w| w.daa_score);
        let row_height = table_row_height(ui);
        // Fixed columns (an `auto` column grows to its content after the remainder was
        // sized, and the row outgrows the card): the address and the transaction id
        // shorten to what their columns give them.
        let mut table = page_table(ui, height).column(Column::exact(150.0));
        if with_account {
            table = table.column(Column::exact(110.0).clip(true));
        }
        let mut table = table
            .column(Column::exact(100.0))
            .column(Column::exact(110.0));
        if with_usd {
            table = table.column(Column::exact(80.0));
        }
        let mut table = table
            .column(Column::exact(70.0))
            .column(Column::remainder().at_least(150.0).clip(true))
            .column(Column::exact(100.0));
        if with_label {
            table = table.column(Column::exact(60.0).clip(true));
        }
        let table = table.column(Column::exact(28.0));
        let mut titles = vec!["Time"];
        if with_account {
            titles.push("Account");
        }
        titles.extend(["Kind", "Amount"]);
        if with_usd {
            titles.push("USD now");
        }
        titles.extend(["Fees", "Address", "Transaction"]);
        if with_label {
            titles.push("Label");
        }
        titles.push("");
        table_header(table, &titles).body(|body| {
            table_rows(body, row_height, h.rows.len(), |row| {
                let (a, r) = h.rows[row.index()];
                row.col(|ui| {
                    history_time(ui, r);
                });
                if with_account {
                    row.col(|ui| {
                        ui.label(account_title(a));
                    });
                }
                row.col(|ui| {
                    history_kind(ui, r);
                });
                row.col(|ui| {
                    ui.label(history_amount(r));
                });
                if with_usd {
                    row.col(|ui| {
                        ui.label(RichText::new(usd(app, r.value).unwrap_or("—".into())).weak())
                            .on_hover_text("At today's price, not the price at the time");
                    });
                }
                row.col(|ui| {
                    ui.label(r.fees.map(kas).unwrap_or_else(|| "—".into()));
                });
                row.col(|ui| {
                    // Received at (incoming), or paid to (outgoing: the first output
                    // that isn't one of the accounts' shown).
                    let shown: Vec<&String> = if r.kind.is_incoming() {
                        r.addresses.iter().collect()
                    } else {
                        r.addresses
                            .iter()
                            .filter(|x| !h.own.contains(x.as_str()))
                            .collect()
                    };
                    match shown.first() {
                        Some(first) => {
                            // One of the accounts' own: no label chip (it would name
                            // the account the row already does).
                            if h.own.contains(first.as_str()) {
                                address_bare(ui, first);
                            } else {
                                address(ui, first);
                            }
                            if shown.len() > 1 {
                                ui.label(RichText::new(format!("+{}", shown.len() - 1)).weak())
                                    .on_hover_text(
                                        shown[1..]
                                            .iter()
                                            .map(|s| s.as_str())
                                            .collect::<Vec<_>>()
                                            .join("\n"),
                                    );
                            }
                        }
                        None if !r.addresses.is_empty() => {
                            ui.label(
                                RichText::new(if with_account {
                                    "this wallet"
                                } else {
                                    "this account"
                                })
                                .weak(),
                            );
                        }
                        None => {
                            ui.label(RichText::new("—").weak());
                        }
                    }
                });
                row.col(|ui| transaction_id(ui, &r.txid));
                if with_label {
                    row.col(|ui| {
                        if label_cell(ui, r.label.as_deref()) {
                            self.open_dialog(Dialog::Label {
                                kind: LabelKind::Transaction,
                                key: r.txid.clone(),
                                text: r.label.clone().unwrap_or_default(),
                            });
                        }
                    });
                }
                row.col(|ui| {
                    ui.menu_button("⋯", |ui| {
                        // Offered on recent outgoing rows: the record's maturity says
                        // nothing about whether the node accepted the transaction (the
                        // mempool lookup in the dialog answers that), but one older than
                        // the mempool keeps anything is long settled.
                        let outgoing =
                            matches!(r.kind, HistoryKind::Outgoing | HistoryKind::TransferOut);
                        let recent = r.pending
                            || daa
                                .is_none_or(|d| d.saturating_sub(r.block_daa_score) < SPEED_UP_DAA);
                        let can = outgoing && recent && !a.watch_only;
                        if ui
                            .add_enabled(can, Button::new("Speed up…"))
                            .on_hover_text(
                                "If it still waits in the mempool, replace it with one paying \
                                 a higher fee",
                            )
                            .on_disabled_hover_text(if !outgoing {
                                "Only a transaction of yours can be sped up"
                            } else if a.watch_only {
                                "A watch-only account can't sign"
                            } else {
                                "Long accepted: nothing waits in the mempool"
                            })
                            .clicked()
                        {
                            self.open_dialog(Dialog::SpeedUp {
                                account: a.id.clone(),
                                txid: r.txid.clone(),
                                rate: app
                                    .wallets
                                    .fee_rates
                                    .map(|f| format!("{:.2}", f.priority.max(1.0) * 2.0))
                                    .unwrap_or_else(|| "2".into()),
                                password: Pw::default(),
                                passphrase: Pw::default(),
                                needs_passphrase: needs_passphrase(app, file, a),
                                estimated: None,
                            });
                            ui.close();
                        }
                        if ui.button("Label…").clicked() {
                            self.open_dialog(Dialog::Label {
                                kind: LabelKind::Transaction,
                                key: r.txid.clone(),
                                text: r.label.clone().unwrap_or_default(),
                            });
                            ui.close();
                        }
                        if ui.button("Copy transaction id").clicked() {
                            ui.ctx().copy_text(r.txid.clone());
                            ui.close();
                        }
                    });
                });
            });
        });
        true
    }

    /// Sign a message with one of the account's addresses, or check a signature.
    fn message_view(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
    ) {
        let needs_passphrase = needs_passphrase(app, file, a);
        weighted_columns(ui, [1.0, 1.0], 380.0, |[left, right]| {
            card(left, "Sign", |ui| {
                if a.watch_only {
                    placeholder(ui, "A watch-only account has no keys to sign with.");
                    return;
                }
                // The address follows the account on show.
                let account_key = format!("{file}/{}", a.id);
                if self.message_account != account_key {
                    self.message_account = account_key;
                    self.message.address.clear();
                }
                let f = &mut self.message;
                if f.address.is_empty()
                    && let Some(r) = &a.receive_address
                {
                    f.address = r.clone();
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Address").color(theme::LABEL));
                    egui::ComboBox::from_id_salt("wallet_message_address")
                        .width(360.0)
                        .selected_text(shorten_middle(&f.address, 44))
                        .show_ui(ui, |ui| {
                            for r in &a.addresses {
                                let text = format!(
                                    "{} {} | {}",
                                    r.chain.label(),
                                    r.index,
                                    shorten_middle(&r.address, 36)
                                );
                                ui.selectable_value(&mut f.address, r.address.clone(), text);
                            }
                        });
                });
                ui.add(
                    TextEdit::multiline(&mut f.text)
                        .hint_text("the message")
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                password_field(ui, &mut f.password, "wallet password");
                if needs_passphrase {
                    password_field(ui, &mut f.passphrase, "BIP39 passphrase");
                }
                let ok = !f.text.is_empty() && !f.address.is_empty() && !f.password.is_empty();
                if ui.add_enabled(ok, primary_button("Sign")).clicked() {
                    self.request_seq += 1;
                    let request = self.request_seq;
                    let f = &mut self.message;
                    f.request = Some(request);
                    send(
                        cmd_tx,
                        WalletCommand::SignMessage {
                            request,
                            file: file.into(),
                            account: a.id.clone(),
                            address: f.address.clone(),
                            message: f.text.clone(),
                            wallet_secret: f.password.take(),
                            payment_secret: needs_passphrase.then(|| f.passphrase.take()),
                        },
                    );
                }
                let answer = app
                    .wallets
                    .signed_message
                    .as_ref()
                    .filter(|m| Some(m.request) == self.message.request);
                match answer.map(|m| &m.result) {
                    Some(Ok(sig)) => {
                        ui.label(RichText::new("Signature").color(theme::LABEL));
                        copy_value_of(ui, &shorten_middle(sig, 48), sig, "Copy the signature");
                    }
                    Some(Err(e)) => {
                        ui.label(RichText::new(e).color(theme::ERROR));
                    }
                    None if self.message.request.is_some() => placeholder(ui, "Signing…"),
                    None => {}
                }
            });
            card(right, "Verify", |ui| {
                let f = &mut self.message;
                ui.add(
                    TextEdit::singleline(&mut f.verify_address)
                        .hint_text(format!("{}… address", address_prefix(&wallet_network(app))))
                        .desired_width(f32::INFINITY),
                );
                ui.add(
                    TextEdit::multiline(&mut f.verify_text)
                        .hint_text("the message, exactly as signed")
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                ui.add(
                    TextEdit::singleline(&mut f.verify_signature)
                        .hint_text("signature (hex)")
                        .desired_width(f32::INFINITY),
                );
                if !f.verify_address.trim().is_empty() && !f.verify_signature.trim().is_empty() {
                    match x4kas_core::wallet::message::verify(
                        &f.verify_address,
                        &f.verify_text,
                        &f.verify_signature,
                    ) {
                        Ok(true) => {
                            ui.label(
                                RichText::new("✔ Valid: the address's key signed this message")
                                    .color(theme::OK),
                            );
                        }
                        Ok(false) => {
                            ui.label(
                                RichText::new("✘ Not valid for this address and message")
                                    .color(theme::ERROR),
                            );
                        }
                        Err(e) => {
                            ui.label(RichText::new(format!("{e:#}")).color(theme::ERROR));
                        }
                    }
                }
            });
        });
    }

    /// Offline signing: read, sign or broadcast a PSKB; one made from Send shows here.
    fn offline_view(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
    ) {
        let needs_passphrase = needs_passphrase(app, file, a);
        let outcome = app
            .wallets
            .pskb
            .as_ref()
            .filter(|o| Some(o.request) == self.offline.request)
            .cloned();
        // A bundle made, read or signed here: its text replaces the field (ready for the
        // next step) and its summary is the reviewed one for that text.
        if let Some(Ok(PskbDone::Bundle { text, summary })) = outcome.as_ref().map(|o| &o.result)
            && self
                .offline
                .reviewed
                .as_ref()
                .is_none_or(|(t, acc, _)| t != text || *acc != self.offline.request_account)
        {
            self.offline.text = text.clone();
            self.offline.reviewed = Some((
                text.clone(),
                self.offline.request_account.clone(),
                summary.clone(),
            ));
        }
        let connected = app
            .wallets
            .open
            .get(file)
            .is_some_and(|w| w.sync == SyncView::Synced);
        let reviewed = self.offline.summary_for(&a.id).cloned();
        let mut confirm: Option<PskbAction> = None;
        card(ui, "Offline signing (PSKB)", |ui| {
            // Where the bundle in the field stands.
            let step = match &reviewed {
                Some(s) if s.is_signed() => 3,
                Some(_) => 2,
                None if !self.offline.text.trim().is_empty() => 2,
                None => 1,
            };
            pskb_stepper(ui, step);
            ui.label(
                RichText::new(
                    "1. Make the unsigned bundle from Send (a watch-only account can).\n\
                     2. On the machine with the key, open the same wallet, paste it here, read it \
                     and sign.\n\
                     3. Back online, paste the signed bundle, read it and broadcast it.",
                )
                .weak(),
            );
            ui.add(
                TextEdit::multiline(&mut self.offline.text)
                    .hint_text("PSKB…")
                    .desired_rows(5)
                    .desired_width(f32::INFINITY),
            );
            let has_text = !self.offline.text.trim().is_empty();
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(has_text, Button::new("Read"))
                    .on_hover_text("Show what the bundle does")
                    .clicked()
                {
                    self.request_seq += 1;
                    self.offline.request = Some(self.request_seq);
                    self.offline.request_account = a.id.clone();
                    send(
                        cmd_tx,
                        WalletCommand::PskbRead {
                            request: self.request_seq,
                            file: file.into(),
                            account: a.id.clone(),
                            text: self.offline.text.clone(),
                        },
                    );
                }
                if has_text {
                    copy_value_of(ui, "Copy", self.offline.text.trim(), "Copy the bundle");
                }
                let can_broadcast = connected && reviewed.as_ref().is_some_and(|s| s.is_signed());
                if ui
                    .add_enabled(can_broadcast, Button::new("Broadcast…"))
                    .on_hover_text(if !connected {
                        "Needs the wallet synced with a node"
                    } else if reviewed.is_none() {
                        "Read the bundle first"
                    } else {
                        "Submit the signed bundle's transactions, after a last look"
                    })
                    .clicked()
                {
                    confirm = Some(PskbAction::Broadcast);
                }
                if !a.watch_only {
                    let refusal = reviewed.as_ref().and_then(|s| s.refusal());
                    let can_sign = reviewed.is_some() && refusal.is_none();
                    if ui
                        .add_enabled(can_sign, primary_button("Sign…"))
                        .on_hover_text(match (&reviewed, &refusal) {
                            (None, _) => "Read the bundle first".to_string(),
                            (_, Some(why)) => format!("Won't sign: {why}"),
                            _ => format!(
                                "Sign with {}'s keys (no node needed), after a last look",
                                a.display_name()
                            ),
                        })
                        .clicked()
                    {
                        confirm = Some(PskbAction::Sign);
                    }
                }
            });
            if has_text && reviewed.is_none() && self.offline.reviewed.is_some() {
                ui.label(RichText::new("The text changed since it was read: read it again").weak());
            }
        });
        if let Some(action) = confirm
            && let Some(summary) = reviewed.clone()
        {
            self.open_dialog(Dialog::PskbConfirm {
                file: file.to_string(),
                account: a.id.clone(),
                action,
                text: self.offline.text.trim().to_string(),
                summary: Box::new(summary),
                password: Pw::default(),
                passphrase: Pw::default(),
                needs_passphrase,
            });
        }
        ui.add_space(CARD_GAP);
        card(ui, "Bundle", |ui| match outcome.map(|o| o.result) {
            Some(Ok(PskbDone::Bundle { .. })) if reviewed.is_some() => {
                if let Some(s) = &reviewed {
                    pskb_summary(ui, app, s);
                }
            }
            Some(Ok(PskbDone::Bundle { .. })) => {
                placeholder(ui, "The text changed since it was read: read it again")
            }
            Some(Ok(PskbDone::Broadcast { txids, error })) => {
                if error.is_none() {
                    ui.label(RichText::new("Broadcast").color(theme::OK));
                }
                for t in &txids {
                    transaction_id(ui, t);
                }
                if let Some(e) = error {
                    ui.label(
                        RichText::new(format!("Stopped after {} transaction(s): {e}", txids.len()))
                            .color(theme::ERROR),
                    );
                }
            }
            Some(Err(e)) => {
                ui.label(RichText::new(e).color(theme::ERROR));
            }
            None if self.offline.request.is_some() => placeholder(ui, "Working…"),
            None => placeholder(ui, "Paste a bundle and Read it, or make one from Send"),
        });
    }

    // --- Dialogs ---

    fn dialogs(&mut self, ctx: &egui::Context, app: &mut App, cmd_tx: &CommandSender, close: bool) {
        // A request's answer: its "done" closes the dialog, its failure shows in it.
        if let Some(w) = &self.dialog_wait
            && let Some(n) = app.wallets.notices.iter().find(|n| {
                n.request == Some(w.request)
                    && matches!(n.level, NoticeLevel::Done | NoticeLevel::Failed)
            })
        {
            match n.level {
                NoticeLevel::Failed => {
                    self.dialog_error = Some(n.text.clone());
                    self.dialog_wait = None;
                    // Back to the field, which the failed attempt emptied.
                    self.dialog_focus = true;
                }
                _ => {
                    self.close_dialog(app);
                }
            }
        }
        let Some(mut dialog) = self.dialog.take() else {
            self.dialog_scope = None;
            return;
        };
        // A dialog acting on the wallet and account on show closes when another is
        // picked (the sidebar stays clickable), so it never acts on one it didn't show.
        let scope = (
            app.wallets.selected.clone(),
            app.wallets
                .selected
                .as_ref()
                .and_then(|f| app.wallets.selected_account.get(f).cloned()),
        );
        if dialog.follows_selection() {
            match &self.dialog_scope {
                Some(s) if *s != scope => {
                    self.dialog_scope = None;
                    return;
                }
                Some(_) => {}
                None => self.dialog_scope = Some(scope),
            }
        }
        let file = app.wallets.selected.clone().unwrap_or_default();
        let mut keep = true;
        // A dialog opens centred in the window as it is now (egui would remember where
        // the last one was dragged to, in a window since resized).
        let first_frame = self.dialog_focus;
        let center = ctx.content_rect().center();
        let window = move |title: &str| {
            let w = egui::Window::new(title.to_string())
                .id(egui::Id::new("wallet_dialog"))
                .resizable(false)
                .default_width(460.0);
            if first_frame {
                w.current_pos(center)
            } else {
                w
            }
        };
        match &mut dialog {
            Dialog::Open { file: f, password } => {
                let name = app
                    .wallets
                    .files
                    .iter()
                    .find(|x| x.file == *f)
                    .map(|x| x.display_name().to_string())
                    .unwrap_or_else(|| f.clone());
                let title = format!("Unlock {name}");
                keep = modal_window(ctx, window(&title), close, |ui| {
                    ui.label("The wallet's password:");
                    let r = password_field(ui, password, "password");
                    self.focus_first(&r);
                    let enter = enter_on(ui, &[&r]);
                    match self.dialog_footer(ui, app, "Unlock", !password.is_empty(), enter, false)
                    {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            f,
                            WalletCommand::Open {
                                file: f.clone(),
                                secret: password.take(),
                            },
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::Create(w) => {
                let title = match w.step {
                    CreateStep::Kind => "Add a wallet",
                    _ if w.import => "Restore a wallet",
                    _ => "Create a wallet",
                };
                keep = modal_window(ctx, window(title), close, |ui| {
                    keep = self.create_wizard(ui, app, cmd_tx, w);
                }) && keep;
                if w.import_file {
                    // The wizard handed over to the file import.
                    app.wallets.generated_mnemonic = None;
                    self.open_dialog(Dialog::ImportFile {
                        path: default_kaspa_dir(),
                    });
                    return;
                }
                if !keep {
                    app.wallets.generated_mnemonic = None;
                    app.wallets.discovery = None;
                }
            }
            Dialog::ImportFile { path } => {
                keep = modal_window(ctx, window("Import a wallet file"), close, |ui| {
                    ui.label(
                        "A .wallet file from kaspa-ng or kaspa-cli: it is copied into x4kas's \
                         wallets folder, then unlocks with its own password.",
                    );
                    let r = ui.add(TextEdit::singleline(path).desired_width(420.0));
                    self.focus_first(&r);
                    let enter = enter_on(ui, &[&r]);
                    let ok = path.trim().ends_with(".wallet");
                    match self.dialog_footer(ui, app, "Import", ok, enter, false) {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            "",
                            WalletCommand::ImportFile(expand_home(path.trim())),
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::AddKey {
                mnemonic,
                use_passphrase,
                passphrase,
                password,
                accounts,
            } => {
                keep = modal_window(ctx, window("Add a key"), close, |ui| {
                    ui.label("The recovery phrase (12 or 24 words):");
                    let r = secret_field(
                        ui,
                        TextEdit::multiline(&mut mnemonic.0)
                            .password(true)
                            .desired_rows(2)
                            .desired_width(420.0),
                    );
                    self.focus_first(&r);
                    let valid = x4kas_core::wallet::validate_mnemonic(&mnemonic.0);
                    if !mnemonic.is_empty()
                        && let Err(e) = &valid
                    {
                        ui.label(RichText::new(format!("{e:#}")).color(theme::ERROR));
                    }
                    ui.checkbox(use_passphrase, "It has a BIP39 passphrase");
                    if *use_passphrase {
                        password_field(ui, passphrase, "BIP39 passphrase");
                    }
                    ui.horizontal(|ui| {
                        ui.label("HD accounts to create");
                        ui.add(TextEdit::singleline(accounts).desired_width(40.0));
                    });
                    let p = password_field(ui, password, "wallet password");
                    let enter = enter_on(ui, &[&p]);
                    let n = accounts
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|n| (1..=100).contains(n));
                    let ok = valid.is_ok() && n.is_some() && !password.is_empty();
                    match self.dialog_footer(ui, app, "Add key", ok, enter, false) {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            &file,
                            WalletCommand::AddKey {
                                file: file.clone(),
                                wallet_secret: password.take(),
                                // Kept in the field, so a wrong password doesn't cost
                                // the typing.
                                mnemonic: Secret::from(mnemonic.0.as_str()),
                                passphrase: use_passphrase
                                    .then(|| Secret::from(passphrase.0.as_str())),
                                name: None,
                                accounts: n.unwrap_or(1),
                            },
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::NewAccount {
                key_id,
                needs_passphrase,
                name,
                index,
                password,
                passphrase,
            } => {
                keep = modal_window(ctx, window("New HD account"), close, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Name");
                        let r = ui.add(
                            TextEdit::singleline(name)
                                .hint_text("optional")
                                .desired_width(200.0),
                        );
                        self.focus_first(&r);
                    });
                    ui.label(
                        RichText::new(format!("Account {index} (m/44'/111111'/{index}')")).weak(),
                    );
                    let p = password_field(ui, password, "wallet password");
                    let mut fields = vec![&p];
                    let pp;
                    if *needs_passphrase {
                        pp = password_field(ui, passphrase, "BIP39 passphrase");
                        fields.push(&pp);
                    }
                    let enter = enter_on(ui, &fields);
                    match self.dialog_footer(ui, app, "Create", !password.is_empty(), enter, false)
                    {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            &file,
                            WalletCommand::CreateAccount {
                                file: file.clone(),
                                wallet_secret: password.take(),
                                key_id: key_id.clone(),
                                passphrase: needs_passphrase.then(|| passphrase.take()),
                                name: Some(name.trim().to_string()).filter(|n| !n.is_empty()),
                            },
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::FindAccounts {
                key_id,
                needs_passphrase,
                password,
                passphrase,
            } => {
                keep = modal_window(ctx, window("Find used accounts"), close, |ui| {
                    ui.label(format!(
                        "Looks on the node for this key's accounts that hold funds (or that the \
                         address index saw used), up to {} unused in a row, and adds every \
                         account up to the last used one that the wallet lacks.",
                        x4kas_core::wallet::DISCOVER_ACCOUNTS
                    ));
                    let p = password_field(ui, password, "wallet password");
                    self.focus_first(&p);
                    let mut fields = vec![&p];
                    let pp;
                    if *needs_passphrase {
                        pp = password_field(ui, passphrase, "BIP39 passphrase");
                        fields.push(&pp);
                    }
                    let enter = enter_on(ui, &fields);
                    match self.dialog_footer(ui, app, "Search", !password.is_empty(), enter, false)
                    {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            &file,
                            WalletCommand::FindAccounts {
                                file: file.clone(),
                                wallet_secret: password.take(),
                                key_id: key_id.clone(),
                                passphrase: needs_passphrase.then(|| passphrase.take()),
                            },
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::ImportXpub {
                name,
                xpub,
                password,
            } => {
                keep = modal_window(ctx, window("Watch-only account"), close, |ui| {
                    ui.label(
                        "An account-level extended public key (kpub/xpub, m/44'/111111'/n'): the \
                         account's addresses and balances show, nothing can be signed.",
                    );
                    let r = ui.add(
                        TextEdit::multiline(xpub)
                            .desired_rows(2)
                            .desired_width(420.0),
                    );
                    self.focus_first(&r);
                    ui.horizontal(|ui| {
                        ui.label("Name");
                        ui.add(
                            TextEdit::singleline(name)
                                .hint_text("optional")
                                .desired_width(200.0),
                        );
                    });
                    let p = password_field(ui, password, "wallet password");
                    let enter = enter_on(ui, &[&p]);
                    let ok = !xpub.trim().is_empty() && !password.is_empty();
                    match self.dialog_footer(ui, app, "Add", ok, enter, false) {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            &file,
                            WalletCommand::ImportXpub {
                                file: file.clone(),
                                wallet_secret: password.take(),
                                name: Some(name.trim().to_string()).filter(|n| !n.is_empty()),
                                xpub: xpub.trim().to_string(),
                            },
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::RenameAccount {
                account,
                name,
                password,
            } => {
                keep = modal_window(ctx, window("Rename account"), close, |ui| {
                    let r = ui.add(TextEdit::singleline(name).desired_width(260.0));
                    self.focus_first(&r);
                    let p = password_field(ui, password, "wallet password");
                    ui.label(
                        RichText::new("The password is needed: the wallet file is re-encrypted.")
                            .weak(),
                    );
                    let enter = enter_on(ui, &[&r, &p]);
                    match self.dialog_footer(ui, app, "Rename", !password.is_empty(), enter, false)
                    {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            &file,
                            WalletCommand::RenameAccount {
                                file: file.clone(),
                                account: account.clone(),
                                name: Some(name.trim().to_string()),
                                secret: password.take(),
                            },
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::RenameWallet { title, password } => {
                keep = modal_window(ctx, window("Rename wallet"), close, |ui| {
                    let r = ui.add(TextEdit::singleline(title).desired_width(260.0));
                    self.focus_first(&r);
                    let p = password_field(ui, password, "wallet password");
                    ui.label(
                        RichText::new("The password is needed: the wallet file is re-encrypted.")
                            .weak(),
                    );
                    let enter = enter_on(ui, &[&r, &p]);
                    let ok = !title.trim().is_empty() && !password.is_empty();
                    match self.dialog_footer(ui, app, "Rename", ok, enter, false) {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            &file,
                            WalletCommand::Rename {
                                file: file.clone(),
                                title: title.trim().to_string(),
                                secret: password.take(),
                            },
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::ChangePassword { old, new, again } => {
                keep = modal_window(ctx, window("Change password"), close, |ui| {
                    let o = password_field(ui, old, "current password");
                    self.focus_first(&o);
                    let n = password_field(ui, new, "new password");
                    strength_bar(ui, &new.0);
                    let a = password_field(ui, again, "new password again");
                    let weak = password_problem(&new.0);
                    let differ = !again.is_empty() && new.0 != again.0;
                    if let Some(p) = weak.as_deref().filter(|_| !new.is_empty()) {
                        ui.label(RichText::new(p).color(theme::ERROR));
                    } else if differ {
                        ui.label(RichText::new("The new passwords differ").color(theme::ERROR));
                    }
                    let enter = enter_on(ui, &[&o, &n, &a]);
                    let ok = !old.is_empty() && weak.is_none() && new.0 == again.0;
                    match self.dialog_footer(ui, app, "Change", ok, enter, false) {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            &file,
                            WalletCommand::ChangeSecret {
                                file: file.clone(),
                                old: old.take(),
                                new: new.take(),
                            },
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::Delete { file: f, typed } => {
                let name = app
                    .wallets
                    .files
                    .iter()
                    .find(|x| x.file == *f)
                    .map(|x| x.display_name().to_string())
                    .unwrap_or_else(|| f.clone());
                keep = modal_window(ctx, window("Delete wallet"), close, |ui| {
                    ui.label(format!(
                        "Move `{f}.wallet` to the wallets folder's trash? The app keeps no other copy."
                    ));
                    ui.label(
                        RichText::new(
                            "Without its recovery phrase, funds on its keys can't be recovered \
                             once the file is gone.",
                        )
                        .color(theme::WARN),
                    );
                    ui.add_space(4.0);
                    ui.label(format!("Type the wallet's name, {name}, to confirm:"));
                    let r = ui.add(TextEdit::singleline(typed).desired_width(260.0));
                    self.focus_first(&r);
                    let enter = enter_on(ui, &[&r]);
                    let ok = typed.trim() == name;
                    match self.dialog_footer(ui, app, "Move to trash", ok, enter, true) {
                        Footer::Submit => {
                            self.submit(app, cmd_tx, f, WalletCommand::Delete(f.clone()))
                        }
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::Label { kind, key, text } => {
                let title = format!("Label this {}", kind.label());
                keep = modal_window(ctx, window(&title), close, |ui| {
                    ui.label(RichText::new(shorten_middle(key, 72)).weak());
                    let r = ui.add(
                        TextEdit::singleline(text)
                            .hint_text("label (empty removes it)")
                            .desired_width(360.0),
                    );
                    self.focus_first(&r);
                    let enter = enter_on(ui, &[&r]);
                    ui.horizontal(|ui| {
                        if ui.add(primary_button("Save")).clicked() || enter {
                            send(
                                cmd_tx,
                                WalletCommand::SetLabel {
                                    file: file.clone(),
                                    kind: *kind,
                                    key: key.clone(),
                                    label: text.trim().to_string(),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                    ui.label(
                        RichText::new("Labels are kept beside the wallet file, not encrypted.")
                            .weak(),
                    );
                }) && keep;
            }
            Dialog::ImportLabels { path } => {
                keep = modal_window(ctx, window("Import labels (BIP329)"), close, |ui| {
                    ui.label(
                        "A BIP329 file (JSON lines) from Sparrow, Electrum or another x4kas: its \
                         address, transaction and output labels, and freezes for the outputs it \
                         marks unspendable.",
                    );
                    let r = ui.add(
                        TextEdit::singleline(path)
                            .hint_text("~/labels.jsonl")
                            .desired_width(420.0),
                    );
                    self.focus_first(&r);
                    let enter = enter_on(ui, &[&r]);
                    let ok = !path.trim().is_empty();
                    match self.dialog_footer(ui, app, "Import", ok, enter, false) {
                        Footer::Submit => self.submit(
                            app,
                            cmd_tx,
                            &file,
                            WalletCommand::ImportLabels {
                                file: file.clone(),
                                path: expand_home(path.trim()),
                            },
                        ),
                        Footer::Cancel => keep = false,
                        Footer::Nothing => {}
                    }
                }) && keep;
            }
            Dialog::SpeedUp {
                account,
                txid,
                rate,
                password,
                passphrase,
                needs_passphrase,
                estimated,
            } => {
                let state = app
                    .wallets
                    .speed_up
                    .clone()
                    .filter(|s| &s.txid == txid && s.file == file);
                let parsed = rate
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|r| r.is_finite() && (1.0..=MAX_FEE_RATE).contains(r));
                // Work the fees out again for each new rate.
                if let Some(r) = parsed
                    && *estimated != Some(r)
                    && !state.as_ref().is_some_and(|s| s.busy)
                {
                    *estimated = Some(r);
                    send(
                        cmd_tx,
                        WalletCommand::SpeedUp {
                            file: file.clone(),
                            account: account.clone(),
                            txid: txid.clone(),
                            fee_rate: r,
                            secrets: None,
                            expected: None,
                        },
                    );
                }
                keep = modal_window(ctx, window("Speed up a transaction"), close, |ui| {
                    ui.label(
                        "Replaces the transaction, while it waits in the mempool, with one paying \
                         a higher fee: the same inputs and payments, less change.",
                    );
                    transaction_id(ui, txid);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Fee rate").color(theme::LABEL));
                        ui.add(TextEdit::singleline(rate).desired_width(80.0));
                        ui.label(RichText::new("sompi/gram").weak());
                        if let Some(f) = app.wallets.fee_rates {
                            ui.label(
                                RichText::new(format!("(node: priority {:.2})", f.priority)).weak(),
                            );
                        }
                    });
                    match &state {
                        Some(s) if s.replaced_by.is_some() => {
                            ui.label(RichText::new("Replaced by").color(theme::OK));
                            transaction_id(ui, s.replaced_by.as_deref().unwrap_or_default());
                        }
                        Some(s) if s.busy => placeholder(ui, "Working…"),
                        Some(s) => {
                            if let Some(q) = &s.quote {
                                kv_grid(ui, "speed_up_fees", |ui| {
                                    for (a, v) in &q.payments {
                                        kv_with(ui, "Pays", |ui| {
                                            address_bare(ui, a);
                                            ui.label(kas_usd(app, *v));
                                        });
                                    }
                                    if q.payments.is_empty() {
                                        kv(ui, "Pays", "this account's change address");
                                    }
                                    kv(ui, "Fees now", kas_usd(app, q.old_fees));
                                    kv(ui, "Fees after", kas_usd(app, q.new_fees));
                                });
                                if !q.payments.is_empty() {
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new(
                                            "The replacement pays exactly these, as the original \
                                             did: check every group.",
                                        )
                                        .color(theme::LABEL),
                                    );
                                    for (a, _) in &q.payments {
                                        address_in_groups(ui, a);
                                    }
                                }
                            }
                            if let Some(e) = &s.error {
                                ui.label(RichText::new(e).color(theme::ERROR));
                            }
                        }
                        None => {}
                    }
                    let done = state.as_ref().is_some_and(|s| s.replaced_by.is_some());
                    if !done {
                        let r = password_field(ui, password, "wallet password");
                        self.focus_first(&r);
                        let mut fields = vec![&r];
                        let pp;
                        if *needs_passphrase {
                            pp = password_field(ui, passphrase, "BIP39 passphrase");
                            fields.push(&pp);
                        }
                        let enter = enter_on(ui, &fields);
                        // The quote on show is this rate's: it's what gets signed.
                        let shown = state
                            .as_ref()
                            .filter(|s| !s.busy && s.error.is_none() && Some(s.fee_rate) == parsed)
                            .and_then(|s| s.quote.clone());
                        let ready = shown.is_some()
                            && parsed.is_some()
                            && *estimated == parsed
                            && !password.is_empty();
                        ui.horizontal(|ui| {
                            if (ui
                                .add_enabled(ready, primary_button("Sign and replace"))
                                .clicked()
                                || (enter && ready))
                                && ready
                            {
                                send(
                                    cmd_tx,
                                    WalletCommand::SpeedUp {
                                        file: file.clone(),
                                        account: account.clone(),
                                        txid: txid.clone(),
                                        fee_rate: parsed.unwrap_or(1.0),
                                        secrets: Some((
                                            password.take(),
                                            needs_passphrase.then(|| passphrase.take()),
                                        )),
                                        expected: shown.clone(),
                                    },
                                );
                            }
                            if ui.button("Close").clicked() {
                                keep = false;
                            }
                        });
                    } else if ui.button("Close").clicked() {
                        keep = false;
                    }
                }) && keep;
            }
            Dialog::Backup(b) => {
                let title = format!("Back up {}", b.key_name);
                keep = modal_window(ctx, window(&title), close, |ui| {
                    keep = self.backup(ui, app, cmd_tx, &file, b);
                }) && keep;
                if !keep {
                    app.wallets.revealed = None;
                }
            }
            Dialog::PskbConfirm {
                file,
                account,
                action,
                text,
                summary,
                password,
                passphrase,
                needs_passphrase,
            } => {
                let title = match action {
                    PskbAction::Sign => "Sign this bundle?",
                    PskbAction::Broadcast => "Broadcast this bundle?",
                };
                let account_name = app
                    .wallets
                    .open
                    .get(file.as_str())
                    .and_then(|w| w.account(account))
                    .map(|a| a.display_name())
                    .unwrap_or_else(|| "(account not open)".into());
                keep = modal_window(ctx, window(title), close, |ui| {
                    kv_grid(ui, "pskb_confirm", |ui| {
                        kv(ui, "Account", format!("{account_name} ({file})"));
                    });
                    pskb_summary(ui, app, summary);
                    ui.add_space(6.0);
                    let sign = *action == PskbAction::Sign;
                    let mut enter = false;
                    if sign {
                        let r = password_field(ui, password, "wallet password");
                        self.focus_first(&r);
                        let mut fields = vec![&r];
                        let pp;
                        if *needs_passphrase {
                            pp = password_field(ui, passphrase, "BIP39 passphrase");
                            fields.push(&pp);
                        }
                        enter = enter_on(ui, &fields);
                    }
                    ui.horizontal(|ui| {
                        let ok = if sign {
                            !password.is_empty() && summary.refusal().is_none()
                        } else {
                            summary.is_signed()
                        };
                        let label = if sign { "Sign" } else { "Broadcast" };
                        if (ui.add_enabled(ok, primary_button(label)).clicked() || (enter && ok))
                            && ok
                        {
                            self.request_seq += 1;
                            self.offline.request = Some(self.request_seq);
                            self.offline.request_account = account.clone();
                            let request = self.request_seq;
                            let reviewed = summary.clone();
                            let cmd = if sign {
                                WalletCommand::PskbSign {
                                    request,
                                    file: file.clone(),
                                    account: account.clone(),
                                    text: text.clone(),
                                    reviewed,
                                    wallet_secret: password.take(),
                                    payment_secret: needs_passphrase.then(|| passphrase.take()),
                                }
                            } else {
                                WalletCommand::PskbBroadcast {
                                    request,
                                    file: file.clone(),
                                    account: account.clone(),
                                    text: text.clone(),
                                    reviewed,
                                }
                            };
                            send(cmd_tx, cmd);
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }) && keep;
            }
            Dialog::ConfirmSend {
                file,
                draft,
                preview,
                password,
                passphrase,
                needs_passphrase,
                usd_rate,
                submitted,
                fee_level,
            } => {
                let file = file.clone();
                let preview = Some((**preview).clone());
                let status_key = (file.clone(), draft.account.clone());
                // The account the draft spends from, whatever the sidebar shows now.
                let account_view = app
                    .wallets
                    .open
                    .get(&file)
                    .and_then(|w| w.account(&draft.account))
                    .cloned();
                let account = account_view
                    .as_ref()
                    .map(|a| a.display_name())
                    .unwrap_or_else(|| "(account not open)".into());
                let wallet_name = app
                    .wallets
                    .open
                    .get(&file)
                    .map(|w| w.file.display_name().to_string())
                    .unwrap_or_else(|| file.clone());
                // The outcome of the send sent from here: it closes the dialog once out,
                // or shows why it failed (a wrong password) for another try.
                if *submitted {
                    match app.wallets.send.get(&status_key) {
                        Some(SendStatus::Sent { .. }) | Some(SendStatus::PartlySent { .. }) => {
                            keep = false;
                        }
                        Some(SendStatus::Failed(e)) => {
                            self.dialog_error = Some(e.clone());
                            self.dialog_focus = true;
                            *submitted = false;
                        }
                        _ => {}
                    }
                }
                let sending = *submitted;
                let fee_level = *fee_level;
                keep = keep
                    && modal_window(ctx, window("Confirm send"), close, |ui| {
                        let consolidate = matches!(draft.target, SendTarget::Consolidate);
                        kv_grid(ui, "wallet_confirm", |ui| {
                            kv(ui, "From", format!("{account} ({wallet_name})"));
                            // The outputs as generated: what gets signed.
                            let max = matches!(draft.target, SendTarget::Max(_));
                            // No label chips here: whose address it is comes from the
                            // wallet's derived addresses, never from a label file.
                            for (a, v) in preview.iter().flat_map(|p| &p.payments) {
                                let own =
                                    preview.iter().flat_map(|p| &p.warnings).find_map(
                                        |w| match w {
                                            SendWarning::OwnAddress {
                                                address, account, ..
                                            } if address == a => Some(account.as_str()),
                                            _ => None,
                                        },
                                    );
                                // Right-aligned: what is added first lands rightmost.
                                kv_with(ui, "To", |ui| {
                                    match own {
                                        Some(acc) => ui.label(
                                            RichText::new(format!("→ this wallet's {acc}"))
                                                .color(theme::OK),
                                        ),
                                        None => ui.label(
                                            RichText::new("→ outside this wallet")
                                                .color(theme::WARN),
                                        ),
                                    };
                                    ui.label(
                                        RichText::new(format!(
                                            "{}{}",
                                            kas_usd(app, *v),
                                            if max { " (max)" } else { "" }
                                        ))
                                        .color(theme::TEXT_BRIGHT),
                                    );
                                });
                                kv_with(ui, "Address", |ui| address_bare(ui, a));
                            }
                            if consolidate {
                                kv(ui, "To", "this account's change address");
                            }
                            if let Some(p) = &preview {
                                let spent = if consolidate {
                                    p.fees
                                } else {
                                    p.amount.saturating_add(p.fees)
                                };
                                kv(ui, "Fees", kas_usd(app, p.fees));
                                kv(ui, "Total", kas_usd(app, spent));
                                if let Some(b) = account_view.as_ref().and_then(|a| a.balance) {
                                    kv(
                                        ui,
                                        "Balance after",
                                        kas_usd(app, b.mature.saturating_sub(spent)),
                                    );
                                }
                                kv(ui, "Transactions", p.transactions.to_string());
                            }
                            // What the fee comes from, as picked on the form.
                            let level = match draft.fee_rate {
                                None => "the node's minimum".to_string(),
                                Some(r) => format!("{fee_level} ({r:.2} sompi/gram)"),
                            };
                            kv(ui, "Fee rate", level);
                            if draft.priority_fee > 0 {
                                kv(ui, "Extra fee", kas_usd(app, draft.priority_fee));
                            }
                            if let Some(payload) = &draft.payload {
                                kv_with(ui, "Payload", |ui| {
                                    ui.label(
                                        RichText::new(String::from_utf8_lossy(payload).to_string())
                                            .color(theme::TEXT_BRIGHT),
                                    )
                                    .on_hover_text(format!(
                                        "{} bytes, written into the transaction for everyone to see",
                                        payload.len()
                                    ));
                                });
                            }
                            kv(
                                ui,
                                "Inputs",
                                match &draft.coins {
                                    CoinControl::Auto => "automatic".to_string(),
                                    CoinControl::Exactly(s) => {
                                        format!("exactly {} selected", s.len())
                                    }
                                    CoinControl::Prefer(s) => format!("{} selected first", s.len()),
                                },
                            );
                        });
                        if let Some(rate) = usd_rate {
                            ui.label(
                                RichText::new(format!(
                                    "The amounts were typed in USD at 1 {} = {}; the amounts \
                                     above are what gets sent.",
                                    unit(app),
                                    format_usd_exact(*rate)
                                ))
                                .weak(),
                            );
                        }
                        let destinations: Vec<&String> = preview
                            .iter()
                            .flat_map(|p| &p.payments)
                            .map(|(a, _)| a)
                            .collect();
                        if !destinations.is_empty() {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "Check every group against the address you were given: \
                                     malware can swap a copied address for its own.",
                                )
                                .color(theme::LABEL),
                            );
                            for d in destinations {
                                address_in_groups(ui, d);
                            }
                        }
                        if let Some(p) = &preview {
                            ui.add_space(4.0);
                            warnings_list(ui, &p.warnings);
                            if let Some(r) = &p.privacy {
                                ui.add_space(4.0);
                                ui.label(RichText::new("Privacy").color(theme::LABEL));
                                privacy_lines(ui, r);
                            }
                        }
                        ui.add_space(6.0);
                        if let Some(e) = &self.dialog_error {
                            ui.label(
                                RichText::new(format!("The send failed: {e}")).color(theme::ERROR),
                            );
                        }
                        let r = password_field(ui, password, "wallet password");
                        self.focus_first(&r);
                        let mut fields = vec![&r];
                        let pp;
                        if *needs_passphrase {
                            pp = password_field(ui, passphrase, "BIP39 passphrase");
                            fields.push(&pp);
                        }
                        let enter = enter_on(ui, &fields);
                        ui.horizontal(|ui| {
                            let ok = !password.is_empty() && preview.is_some() && !sending;
                            if (ui
                                .add_enabled(ok, primary_button("Sign and send"))
                                .on_disabled_hover_text(if sending {
                                    "Sending…"
                                } else {
                                    "Type the wallet's password"
                                })
                                .clicked()
                                || (enter && ok))
                                && ok
                            {
                                // The outcome is read from the status: it starts as
                                // "sending" here, so an earlier failure isn't taken for it.
                                app.wallets.send.insert(
                                    status_key.clone(),
                                    SendStatus::Sending { submitted: 0 },
                                );
                                self.dialog_error = None;
                                *submitted = true;
                                send(
                                    cmd_tx,
                                    WalletCommand::Send {
                                        file: file.clone(),
                                        draft: draft.clone(),
                                        preview: preview.clone().unwrap_or_default(),
                                        wallet_secret: password.take(),
                                        payment_secret: needs_passphrase.then(|| passphrase.take()),
                                    },
                                );
                            }
                            if ui.button("Cancel").clicked() {
                                keep = false;
                            }
                            if sending {
                                ui.label(RichText::new("Sending…").weak());
                            }
                        });
                    })
                    && keep;
            }
        }
        if keep {
            self.dialog = Some(dialog);
        } else {
            self.dialog_scope = None;
            self.dialog_wait = None;
            self.dialog_error = None;
        }
    }

    /// Close the dialog once its request is done, dropping what it held in `App`.
    fn close_dialog(&mut self, app: &mut App) {
        match self.dialog.take() {
            Some(Dialog::Create(_)) => {
                app.wallets.generated_mnemonic = None;
                app.wallets.discovery = None;
            }
            Some(Dialog::Backup(_)) => app.wallets.revealed = None,
            _ => {}
        }
        self.dialog_wait = None;
        self.dialog_error = None;
        self.dialog_scope = None;
    }

    /// The backup dialog's steps: the password, the secret on show, the words asked
    /// back. Returns false once done or cancelled.
    fn backup(
        &mut self,
        ui: &mut Ui,
        app: &mut App,
        cmd_tx: &CommandSender,
        file: &str,
        b: &mut BackupDialog,
    ) -> bool {
        let mut keep = true;
        if let Some(request) = b.waiting {
            if let Some(r) = app.wallets.revealed.take_if(|r| r.request == request) {
                b.shown = Some((r.kind, Pw(r.text.clone())));
                b.waiting = None;
            } else if let Some((_, e)) = app.wallets.reveal_error.take_if(|(r, _)| *r == request) {
                b.error = Some(e);
                b.waiting = None;
            }
        }
        match &b.shown {
            None => {
                ui.label(
                    "The recovery phrase restores this key's accounts in any Kaspa wallet. \
                     Show it only where no one, and no camera, can see the screen.",
                );
                ui.add_space(6.0);
                let r = password_field(ui, &mut b.password, "wallet password");
                self.focus_first(&r);
                if b.needs_passphrase {
                    password_field(ui, &mut b.passphrase, "BIP39 passphrase");
                }
                if let Some(e) = &b.error {
                    ui.label(RichText::new(e).color(theme::ERROR));
                }
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.horizontal(|ui| {
                    let ok = !b.password.is_empty()
                        && (!b.needs_passphrase || !b.passphrase.is_empty())
                        && b.waiting.is_none();
                    if (ui.add_enabled(ok, primary_button("Show")).clicked() || (enter && ok)) && ok
                    {
                        let request = self.next_request();
                        b.waiting = Some(request);
                        b.error = None;
                        send(
                            cmd_tx,
                            WalletCommand::RevealSecret {
                                request,
                                file: file.to_string(),
                                key_id: b.key_id.clone(),
                                wallet_secret: b.password.take(),
                                payment_secret: b.needs_passphrase.then(|| b.passphrase.take()),
                            },
                        );
                    }
                    if b.waiting.is_some() {
                        ui.label(RichText::new("Decrypting…").weak());
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }
            Some((kind, secret)) if b.verify.is_empty() => {
                let kind = *kind;
                ui.label(
                    RichText::new(
                        "Write this down, in order, and keep it offline. Anyone who has it \
                         controls the funds.",
                    )
                    .color(theme::WARN),
                );
                if b.needs_passphrase {
                    ui.label(
                        RichText::new("The BIP39 passphrase is needed too: back it up apart.")
                            .color(theme::WARN),
                    );
                }
                ui.add_space(4.0);
                if kind == "mnemonic" {
                    egui::Grid::new("backup_grid")
                        .num_columns(4)
                        .spacing([18.0, 4.0])
                        .show(ui, |ui| {
                            for (i, word) in secret.0.split_whitespace().enumerate() {
                                ui.label(
                                    RichText::new(format!("{:>2}. {word}", i + 1))
                                        .color(theme::TEXT_BRIGHT),
                                );
                                if i % 4 == 3 {
                                    ui.end_row();
                                }
                            }
                        });
                } else {
                    ui.label(
                        RichText::new(format!("This key is a {kind}, not a mnemonic:")).weak(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(secret.0.as_str()).color(theme::TEXT_BRIGHT),
                        )
                        .wrap(),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add(primary_button("I wrote it down")).clicked() {
                        if kind == "mnemonic" {
                            let n = secret.0.split_whitespace().count();
                            b.verify = x4kas_core::wallet::check_positions(n)
                                .into_iter()
                                .map(|p| (p, String::new()))
                                .collect();
                        } else {
                            send(
                                cmd_tx,
                                WalletCommand::MarkBackedUp {
                                    file: file.to_string(),
                                    key_id: b.key_id.clone(),
                                },
                            );
                            keep = false;
                        }
                    }
                    if ui.button("Close").clicked() {
                        keep = false;
                    }
                });
            }
            Some((_, secret)) => {
                ui.label("Check the backup: type these words from what you wrote down.");
                let words: Vec<&str> = secret.0.split_whitespace().collect();
                let mut all_ok = true;
                let mut first = true;
                for (pos, typed) in &mut b.verify {
                    ui.horizontal(|ui| {
                        ui.label(format!("Word {}", *pos + 1));
                        let r = ui.add(TextEdit::singleline(typed).desired_width(140.0));
                        if first && self.dialog_focus {
                            r.request_focus();
                            self.dialog_focus = false;
                        }
                        first = false;
                    });
                    all_ok &= words
                        .get(*pos)
                        .is_some_and(|wd| wd.eq_ignore_ascii_case(typed.trim()));
                }
                ui.horizontal(|ui| {
                    if ui.add_enabled(all_ok, primary_button("Confirm")).clicked() {
                        send(
                            cmd_tx,
                            WalletCommand::MarkBackedUp {
                                file: file.to_string(),
                                key_id: b.key_id.clone(),
                            },
                        );
                        keep = false;
                    }
                    if ui.button("Show the words again").clicked() {
                        b.verify.clear();
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }
        }
        keep
    }

    /// The create wizard: what to do, the name, the mnemonic (new and shown once, or
    /// typed), checking the backup, then the password. Returns false once done or
    /// cancelled.
    fn create_wizard(
        &mut self,
        ui: &mut Ui,
        app: &mut App,
        cmd_tx: &CommandSender,
        w: &mut CreateWizard,
    ) -> bool {
        let mut keep = true;
        match w.step {
            CreateStep::Kind => {
                let wide = egui::vec2(ui.available_width().max(360.0), 30.0);
                if ui
                    .add_sized(wide, primary_button("Create a new wallet"))
                    .on_hover_text("A new recovery phrase, shown once for you to write down")
                    .clicked()
                {
                    w.import = false;
                    w.step = CreateStep::Name;
                    self.dialog_focus = true;
                }
                if ui
                    .add_sized(
                        wide,
                        Button::new("Restore a wallet from its recovery phrase"),
                    )
                    .on_hover_text("12 or 24 words from any Kaspa wallet")
                    .clicked()
                {
                    w.import = true;
                    w.step = CreateStep::Name;
                    self.dialog_focus = true;
                }
                if ui
                    .add_sized(wide, Button::new("Import a wallet file"))
                    .on_hover_text("A .wallet file from kaspa-ng or kaspa-cli (~/.kaspa)")
                    .clicked()
                {
                    w.import_file = true;
                }
                ui.add_space(6.0);
                if ui.button("Cancel").clicked() {
                    keep = false;
                }
            }
            CreateStep::Name => {
                let mut name_enter = false;
                ui.horizontal(|ui| {
                    ui.label("Wallet name");
                    let r = ui.add(
                        TextEdit::singleline(&mut w.title)
                            .hint_text("e.g. Savings")
                            .desired_width(260.0),
                    );
                    self.focus_first(&r);
                    name_enter = enter_on(ui, &[&r]);
                });
                if !w.import {
                    ui.horizontal(|ui| {
                        ui.label("Recovery phrase");
                        ui.radio_value(&mut w.words, 24, "24 words")
                            .on_hover_text("The stronger backup, and what most Kaspa wallets make");
                        ui.radio_value(&mut w.words, 12, "12 words");
                    });
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let ok = !w.title.trim().is_empty();
                    if ui
                        .add_enabled(ok, primary_button("Next"))
                        .on_disabled_hover_text("Name the wallet first")
                        .clicked()
                        || (name_enter && ok)
                    {
                        // A phrase already shown stays (the user may have written it
                        // down before going Back to fix the name), unless the other
                        // length was picked.
                        let shown = w.mnemonic.0.split_whitespace().count();
                        if !w.import && shown != w.words as usize {
                            zeroize_string(&mut w.mnemonic.0);
                            send(
                                cmd_tx,
                                WalletCommand::GenerateMnemonic {
                                    request: w.request,
                                    words: w.words,
                                },
                            );
                        }
                        w.step = CreateStep::Mnemonic;
                        self.dialog_focus = true;
                    }
                    if ui.button("Back").clicked() {
                        w.step = CreateStep::Kind;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }
            CreateStep::Mnemonic => {
                if !w.import {
                    if let Some(g) = app
                        .wallets
                        .generated_mnemonic
                        .take_if(|g| g.request == w.request)
                    {
                        w.mnemonic.0 = g.phrase.clone();
                    }
                    if w.mnemonic.is_empty() {
                        placeholder(ui, "Making a recovery phrase…");
                    } else {
                        ui.label(RichText::new(
                            "Write these words down, in order, and keep them offline. They are the only \
                             way to recover the funds, and anyone who has them controls them. Don't \
                             photograph or paste them anywhere.",
                        ).color(theme::WARN));
                        egui::Grid::new("mnemonic_grid")
                            .num_columns(4)
                            .spacing([18.0, 4.0])
                            .show(ui, |ui| {
                                for (i, word) in w.mnemonic.0.split_whitespace().enumerate() {
                                    ui.label(
                                        RichText::new(format!("{:>2}. {word}", i + 1))
                                            .color(theme::TEXT_BRIGHT),
                                    );
                                    if i % 4 == 3 {
                                        ui.end_row();
                                    }
                                }
                            });
                    }
                } else {
                    ui.label("The recovery phrase (12 or 24 words):");
                    let r = secret_field(
                        ui,
                        TextEdit::multiline(&mut w.mnemonic.0)
                            .password(true)
                            .desired_rows(2)
                            .desired_width(420.0),
                    );
                    self.focus_first(&r);
                    if !w.mnemonic.is_empty()
                        && let Err(e) = x4kas_core::wallet::validate_mnemonic(&w.mnemonic.0)
                    {
                        ui.label(RichText::new(format!("{e:#}")).color(theme::ERROR));
                    }
                }
                ui.add_space(4.0);
                ui.checkbox(
                    &mut w.use_passphrase,
                    if w.import {
                        "The phrase has a BIP39 passphrase (a “25th word”)"
                    } else {
                        "Add a BIP39 passphrase (a “25th word”)"
                    },
                );
                if w.use_passphrase {
                    ui.label(
                        RichText::new(
                            "The passphrase is asked for at every send and must be backed up \
                             with the words: the words alone recover different, empty accounts.",
                        )
                        .color(theme::WARN),
                    );
                    password_field(ui, &mut w.passphrase, "BIP39 passphrase");
                    if !w.import {
                        password_field(ui, &mut w.passphrase_again, "again");
                    }
                }
                let valid = x4kas_core::wallet::validate_mnemonic(&w.mnemonic.0).is_ok();
                let pass_ok = !w.use_passphrase
                    || (!w.passphrase.is_empty()
                        && (w.import || w.passphrase.0 == w.passphrase_again.0));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(valid && pass_ok, primary_button("Next"))
                        .clicked()
                    {
                        if w.import {
                            w.step = CreateStep::Secure;
                        } else {
                            let n = w.mnemonic.0.split_whitespace().count();
                            w.verify = x4kas_core::wallet::check_positions(n)
                                .into_iter()
                                .map(|p| (p, String::new()))
                                .collect();
                            w.step = CreateStep::Verify;
                        }
                        self.dialog_focus = true;
                    }
                    if ui.button("Back").clicked() {
                        w.step = CreateStep::Name;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }
            CreateStep::Verify => {
                ui.label("Check the backup: type these words from what you wrote down.");
                let words: Vec<&str> = w.mnemonic.0.split_whitespace().collect();
                let mut all_ok = true;
                let mut first = true;
                let mut verify_enter = false;
                for (pos, typed) in &mut w.verify {
                    ui.horizontal(|ui| {
                        ui.label(format!("Word {}", *pos + 1));
                        let r = ui.add(TextEdit::singleline(typed).desired_width(140.0));
                        if first {
                            if self.dialog_focus {
                                r.request_focus();
                                self.dialog_focus = false;
                            }
                            first = false;
                        }
                        verify_enter |= enter_on(ui, &[&r]);
                    });
                    all_ok &= words
                        .get(*pos)
                        .is_some_and(|wd| wd.eq_ignore_ascii_case(typed.trim()));
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(all_ok, primary_button("Next"))
                        .on_disabled_hover_text("Type the words asked for as you wrote them down")
                        .clicked()
                        || (verify_enter && all_ok)
                    {
                        w.skipped_verify = false;
                        w.step = CreateStep::Secure;
                        self.dialog_focus = true;
                    }
                    if ui.button("Back").clicked() {
                        w.step = CreateStep::Mnemonic;
                    }
                    if ui
                        .button(RichText::new("Back up later").weak())
                        .on_hover_text(
                            "Create the wallet now; it is marked not backed up until you show \
                             its words again and confirm them",
                        )
                        .clicked()
                    {
                        w.skipped_verify = true;
                        w.step = CreateStep::Secure;
                        self.dialog_focus = true;
                    }
                });
            }
            CreateStep::Secure => {
                if w.skipped_verify {
                    ui.label(
                        RichText::new(
                            "The words weren't checked: the wallet will remind you to back them up.",
                        )
                        .color(theme::WARN),
                    );
                }
                ui.label(
                    "A password to encrypt the wallet file (asked to unlock it and at every send):",
                );
                let p = password_field(ui, &mut w.password, "password");
                self.focus_first(&p);
                strength_bar(ui, &w.password.0);
                let a = password_field(ui, &mut w.password_again, "again");
                let weak = password_problem(&w.password.0);
                if let Some(p) = weak.as_deref().filter(|_| !w.password.is_empty()) {
                    ui.label(RichText::new(p).color(theme::ERROR));
                } else if !w.password_again.is_empty() && w.password.0 != w.password_again.0 {
                    ui.label(RichText::new("The passwords differ").color(theme::ERROR));
                }
                let enter = enter_on(ui, &[&p, &a]);
                if w.import {
                    ui.add_space(4.0);
                    let connected =
                        !matches!(app.connection, x4kas_core::app::ActiveConnection::None);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                connected && w.discovery_request.is_none(),
                                Button::new("Find used accounts"),
                            )
                            .on_hover_text(if connected {
                                "Ask the node which of the first BIP44 accounts hold funds, so \
                                 every one of them is created"
                            } else {
                                "Needs a node connection"
                            })
                            .clicked()
                        {
                            let request = self.next_request();
                            w.discovery_request = Some(request);
                            send(
                                cmd_tx,
                                WalletCommand::Discover {
                                    request,
                                    mnemonic: Secret::from(w.mnemonic.0.as_str()),
                                    passphrase: w
                                        .use_passphrase
                                        .then(|| Secret::from(w.passphrase.0.as_str())),
                                },
                            );
                        }
                        if w.discovery_request.is_none() {
                            ui.label(
                                RichText::new("or create account 0 and find the others later")
                                    .weak(),
                            );
                        }
                    });
                    if let Some(req) = w.discovery_request {
                        match app.wallets.discovery.as_ref().filter(|d| d.request == req) {
                            Some(d) => match (&d.error, d.last_account_index) {
                                (Some(e), _) => {
                                    ui.label(RichText::new(e).color(theme::ERROR));
                                }
                                (None, Some(last)) => {
                                    ui.label(format!("Funds found up to account {last}"));
                                    let want = (last + 1).to_string();
                                    if w.accounts != want && w.error.is_none() {
                                        w.accounts = want;
                                        w.error = Some(String::new());
                                    }
                                }
                                (None, None) => {
                                    ui.label(
                                        RichText::new(
                                            "No used account found: account 0 is created. If \
                                             funds turn up later, a key's Find used accounts \
                                             adds their accounts.",
                                        )
                                        .color(theme::WARN),
                                    );
                                }
                            },
                            None => placeholder(ui, "Looking for accounts…"),
                        }
                        if let Some(searched) = app
                            .wallets
                            .discovery
                            .as_ref()
                            .filter(|d| d.request == req)
                            .and_then(|d| d.searched.as_deref())
                        {
                            ui.label(RichText::new(format!("Searched {searched}.")).weak());
                        }
                    }
                }
                egui::CollapsingHeader::new(RichText::new("Advanced").color(theme::LABEL))
                    .id_salt("create_advanced")
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("HD accounts to create");
                            ui.add(TextEdit::singleline(&mut w.accounts).desired_width(40.0));
                            ui.label(
                                RichText::new("(accounts 0, 1, …; more can be added later)").weak(),
                            );
                        });
                    });
                let n = w
                    .accounts
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=100).contains(n));
                let ok = password_problem(&w.password.0).is_none()
                    && w.password.0 == w.password_again.0
                    && n.is_some();
                let label = if w.import {
                    "Restore wallet"
                } else {
                    "Create wallet"
                };
                match self.dialog_footer(ui, app, label, ok, enter, false) {
                    Footer::Submit => self.submit(
                        app,
                        cmd_tx,
                        "",
                        WalletCommand::Create(CreateWallet {
                            title: w.title.trim().to_string(),
                            // Kept in the fields until the wallet is made, so a failure
                            // doesn't cost the typing.
                            wallet_secret: Secret::from(w.password.0.as_str()),
                            mnemonic: Secret::from(w.mnemonic.0.as_str()),
                            passphrase: w
                                .use_passphrase
                                .then(|| Secret::from(w.passphrase.0.as_str())),
                            accounts: n.unwrap_or(1),
                            backed_up: w.import || !w.skipped_verify,
                        }),
                    ),
                    Footer::Cancel => keep = false,
                    Footer::Nothing => {}
                }
            }
        }
        keep
    }
}

/// A history record's kind in the user's words, with what it means on hover.
fn kind_text(kind: HistoryKind) -> (&'static str, &'static str) {
    match kind {
        HistoryKind::Incoming => ("Received", "Funds paid to this account"),
        HistoryKind::Outgoing => ("Sent", "A payment from this account"),
        HistoryKind::Batch => (
            "Consolidation step",
            "Inputs compounded before a payment: funds moved within the account",
        ),
        HistoryKind::Change => ("Change", "What a send returned to this account"),
        HistoryKind::External => (
            "External",
            "A transaction made by another wallet instance with the same keys",
        ),
        HistoryKind::Reorg => ("Reorged out", "A block reorganization returned the funds"),
        HistoryKind::Stasis => (
            "Mined (stasis)",
            "A coinbase reward, not spendable until it matures",
        ),
        HistoryKind::TransferIn => (
            "Transfer in",
            "A transfer within this wallet, from another of its accounts",
        ),
        HistoryKind::TransferOut => (
            "Transfer out",
            "A transfer within this wallet, to another of its accounts",
        ),
    }
}

/// The wallet's own bookkeeping, which the history hides unless asked.
fn hidden_by_default(kind: HistoryKind) -> bool {
    matches!(kind, HistoryKind::Change | HistoryKind::Batch)
}

fn history_time(ui: &mut Ui, r: &HistoryRow) {
    let t = r
        .time_ms
        .map(format_utc)
        .unwrap_or_else(|| format!("DAA {}", r.block_daa_score));
    ui.label(t);
    if r.pending {
        ui.label(RichText::new("pending").color(theme::WARN))
            .on_hover_text("Not matured yet: the funds aren't spendable until it does");
    }
}

fn history_kind(ui: &mut Ui, r: &HistoryRow) {
    let (text, hover) = kind_text(r.kind);
    ui.label(text).on_hover_text(hover);
}

fn history_amount(r: &HistoryRow) -> RichText {
    let (sign, color) = if r.kind.is_incoming() {
        ("+", theme::OK)
    } else {
        ("−", theme::TEXT)
    };
    RichText::new(format!("{sign}{}", kas(r.value))).color(color)
}

/// An inclusion time estimate, short.
fn eta(secs: f64) -> String {
    if secs < 1.0 {
        "<1 s".into()
    } else if secs < 60.0 {
        format!("~{} s", secs.round())
    } else {
        format!("~{} min", (secs / 60.0).round())
    }
}

/// A new password's strength, 0 to 4, with a word for it.
fn password_strength(pw: &str) -> (usize, &'static str) {
    if pw.is_empty() {
        return (0, "");
    }
    let n = pw.chars().count();
    let classes: [fn(char) -> bool; 4] = [
        |c| c.is_lowercase(),
        |c| c.is_uppercase(),
        |c| c.is_ascii_digit(),
        |c| !c.is_alphanumeric(),
    ];
    let classes = classes.iter().filter(|f| pw.chars().any(f)).count();
    let mut score = 0;
    if n >= MIN_PASSWORD_CHARS {
        score += 1;
    }
    if n >= 14 {
        score += 1;
    }
    if classes >= 3 {
        score += 1;
    }
    if n >= 20 || (n >= 16 && classes == 4) {
        score += 1;
    }
    if password_problem(pw).is_some() {
        score = score.min(1);
    }
    let word = match score {
        0 => "too short",
        1 => "weak",
        2 => "fair",
        3 => "good",
        _ => "strong",
    };
    (score, word)
}

/// Four segments lit by the password's strength, with its word.
fn strength_bar(ui: &mut Ui, pw: &str) {
    let (score, word) = password_strength(pw);
    if word.is_empty() {
        return;
    }
    ui.horizontal(|ui| {
        let color = match score {
            0 | 1 => theme::ERROR,
            2 => theme::WARN,
            _ => theme::OK,
        };
        for i in 0..4 {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 5.0), egui::Sense::hover());
            let fill = if i < score { color } else { theme::BORDER };
            ui.painter().rect_filled(rect, 1.0, fill);
        }
        ui.label(RichText::new(word).color(color));
    });
}

/// What the send form's amounts are in: KAS, or USD at the market price if known.
fn amount_unit(app: &App, usd: bool) -> AmountUnit {
    if usd {
        AmountUnit::Usd(price(app))
    } else {
        AmountUnit::Kas
    }
}

/// A table cell with a label, or empty; true when clicked (to edit or add it).
fn label_cell(ui: &mut Ui, label: Option<&str>) -> bool {
    match label {
        Some(l) => ui
            .add(
                egui::Label::new(RichText::new(l).color(theme::ACCENT)).sense(egui::Sense::click()),
            )
            .on_hover_text("Edit the label")
            .clicked(),
        // The empty cell still takes a click, so rows without a menu entry can be labelled.
        None => ui
            .allocate_response(ui.available_size(), egui::Sense::click())
            .on_hover_text("Add a label")
            .clicked(),
    }
}

/// The UTXOs the list shows: filtered by text and state, in the chosen order.
fn shown_utxos<'a>(
    rows: impl Iterator<Item = (&'a AccountView, &'a UtxoRow)>,
    filter: &str,
    state: Option<UtxoState>,
    sort: UtxoSort,
) -> Vec<(&'a AccountView, &'a UtxoRow)> {
    let needle = filter.trim().to_lowercase();
    let mut rows: Vec<(&AccountView, &UtxoRow)> = rows
        .filter(|(_, u)| state.is_none_or(|s| u.state == s))
        .filter(|(_, u)| {
            needle.is_empty()
                || u.address.to_lowercase().contains(&needle)
                || u.outpoint.to_string().contains(&needle)
                || u.label
                    .as_ref()
                    .is_some_and(|l| l.to_lowercase().contains(&needle))
        })
        .collect();
    match sort {
        UtxoSort::Newest => rows.sort_by_key(|(_, x)| std::cmp::Reverse(x.block_daa_score)),
        UtxoSort::Oldest => rows.sort_by_key(|(_, x)| x.block_daa_score),
        UtxoSort::Largest => rows.sort_by_key(|(_, x)| std::cmp::Reverse(x.amount)),
        UtxoSort::Smallest => rows.sort_by_key(|(_, x)| x.amount),
    }
    rows
}

/// The line under a UTXO table: what is shown of the accounts' UTXOs, their total and
/// the frozen share.
fn utxo_footer(ui: &mut Ui, app: &App, shown: usize, accounts: &[&AccountView]) {
    let all: Vec<&UtxoRow> = accounts.iter().flat_map(|a| a.utxos.iter()).collect();
    let total: u64 = all.iter().map(|u| u.amount).sum();
    let frozen: Vec<&&UtxoRow> = all.iter().filter(|u| u.frozen).collect();
    let frozen_total: u64 = frozen.iter().map(|u| u.amount).sum();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!(
                "{shown} of {} UTXOs shown | {} in all",
                all.len(),
                kas_u(app, total)
            ))
            .weak(),
        );
        if !frozen.is_empty() {
            ui.label(
                RichText::new(format!(
                    "| ❄ {} frozen, {}",
                    frozen.len(),
                    kas_u(app, frozen_total)
                ))
                .weak(),
            );
        }
    });
}

/// A UTXO's age from its confirmations (DAA score steps, ten a second): seconds under
/// a minute, whole minutes under an hour, then hours and minutes.
fn age_text(confirmations: u64) -> String {
    let secs = confirmations / 10;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        x4kas_core::format::format_duration(std::time::Duration::from_secs(secs))
    }
}

/// Outgoing rows this many DAA scores old (ten a second: about ten minutes) still
/// offer "Speed up…"; older ones are long out of any mempool.
const SPEED_UP_DAA: u64 = 6_000;

/// An account's name with its BIP44 index, so a named one keeps its place: `Savings
/// (#2)`; an unnamed one is already `Account 2`.
fn account_title(a: &AccountView) -> String {
    match (&a.name, a.account_index) {
        (Some(n), Some(i)) if !n.is_empty() => format!("{n} (#{i})"),
        _ => a.display_name(),
    }
}

/// An address row's balance: the figure, `0` once it was used, a dash while it never
/// received anything.
fn address_balance(r: &x4kas_core::wallet::AddressRow) -> String {
    if r.balance > 0 || r.used {
        kas(r.balance)
    } else {
        "—".into()
    }
}

/// What an account can spend now: its mature balance less the UTXOs it froze.
fn spendable_of(a: &AccountView) -> u64 {
    let frozen: u64 = a.utxos.iter().filter(|u| u.frozen).map(|u| u.amount).sum();
    a.balance
        .map(|b| b.mature.saturating_sub(frozen))
        .unwrap_or_default()
}

/// What a wallet's accounts can spend now, together.
fn spendable(w: &OpenWalletView) -> u64 {
    w.accounts.iter().map(spendable_of).sum()
}

/// `1 UTXO`, `2 UTXOs`.
fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{} {noun}s", format_number(n as u64))
    }
}

/// Whether the account's key needs its BIP39 passphrase to sign.
fn needs_passphrase(app: &App, file: &str, a: &AccountView) -> bool {
    a.key_id
        .as_ref()
        .and_then(|k| {
            app.wallets
                .open
                .get(file)
                .and_then(|w| w.keys.iter().find(|x| &x.id == k))
        })
        .is_some_and(|k| k.has_passphrase)
}

/// The market price, while there is one and the coin trades (mainnet KAS only: a
/// testnet's coin is worth nothing, so no dollar figure is shown for it).
fn price(app: &App) -> Option<f64> {
    if !is_mainnet(&wallet_network(app)) {
        return None;
    }
    app.market_data
        .as_ref()
        .map(|m| m.price_usd)
        .filter(|p| *p > 0.0)
}

/// What `sompi` is worth in USD at the market price, while there is one.
fn usd(app: &App, sompi: u64) -> Option<String> {
    price(app).map(|p| format_usd_exact(sompi_to_usd(sompi, p)))
}

/// An amount with its unit and its USD value when known: `12.5 KAS | $1.84`.
fn kas_usd(app: &App, sompi: u64) -> String {
    match usd(app, sompi) {
        Some(u) => format!("{} | {u}", kas_u(app, sompi)),
        None => kas_u(app, sompi),
    }
}

fn privacy_lines(ui: &mut Ui, report: &PrivacyReport) {
    for (warn, line) in report.lines() {
        let color = if warn { theme::WARN } else { theme::TEXT_DIM };
        ui.label(RichText::new(format!("{} {line}", if warn { "⚠" } else { "•" })).color(color));
    }
}

/// The three steps of offline signing, the current one bright, the ones done in green.
fn pskb_stepper(ui: &mut Ui, current: u8) {
    ui.horizontal(|ui| {
        for (i, name) in ["① Make", "② Sign", "③ Broadcast"].iter().enumerate() {
            let n = i as u8 + 1;
            let text = RichText::new(*name);
            let text = if n < current {
                text.color(theme::OK)
            } else if n == current {
                text.color(theme::TEXT_BRIGHT)
            } else {
                text.weak()
            };
            ui.label(text);
            if n < 3 {
                ui.label(RichText::new("›").weak());
            }
        }
    });
}

/// What a bundle does: every transaction's outputs, those paying outside the account
/// first-class (with the address in groups to check), the account's own (change) marked.
fn pskb_summary(ui: &mut Ui, app: &App, s: &PskbSummary) {
    let n = s.transactions.len();
    kv_grid(ui, "pskb_summary", |ui| {
        kv(ui, "Transactions", n.to_string());
        kv(
            ui,
            "Inputs",
            format!(
                "{} ({} signed) | {}",
                s.inputs,
                s.signed_inputs,
                kas_usd(app, s.input_total)
            ),
        );
        for (i, t) in s.transactions.iter().enumerate() {
            for o in &t.outputs {
                let label = match (n > 1, o.own) {
                    (true, true) => format!("Tx {} change", i + 1),
                    (true, false) => format!("Tx {} pays", i + 1),
                    (false, true) => "Change".to_string(),
                    (false, false) => "Pays".to_string(),
                };
                kv_with(ui, &label, |ui| {
                    match &o.address {
                        // No label chip: ownership is `o.own`, derived, never a label's.
                        Some(address) => address_bare(ui, address),
                        None => {
                            ui.label(RichText::new(o.shown()).color(theme::WARN));
                        }
                    }
                    let amount = kas_usd(app, o.amount);
                    if o.own {
                        ui.label(RichText::new(format!("{amount} (this account)")).weak());
                    } else {
                        ui.label(amount);
                    }
                });
            }
        }
        kv(ui, "Fees", kas_usd(app, s.fees));
    });
    let external: Vec<_> = s.external_outputs().collect();
    if !external.is_empty() {
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Check every group of each address it pays against the one you were given:",
            )
            .color(theme::LABEL),
        );
        for address in external.iter().filter_map(|o| o.address.as_ref()) {
            address_in_groups(ui, address);
        }
    }
    if let Some(why) = s.refusal() {
        ui.label(RichText::new(format!("⚠ This account won't sign it: {why}")).color(theme::ERROR));
    }
    let (text, color) = if s.is_signed() {
        ("Signed: ready to broadcast", theme::OK)
    } else if s.signed_inputs > 0 {
        ("Partly signed", theme::WARN)
    } else {
        ("Not signed", theme::WARN)
    };
    ui.label(RichText::new(text).color(color));
}

fn key_name(key: &KeyView, index: usize) -> String {
    key.name
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("Key {}", index + 1))
}

/// Paint a QR code, black on white with a quiet zone of four modules.
fn qr_code(ui: &mut Ui, qr: &QrMatrix, size: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, theme::QR_LIGHT);
    let module = size / (qr.width as f32 + 8.0);
    let origin = rect.min + egui::vec2(4.0 * module, 4.0 * module);
    for y in 0..qr.width {
        for x in 0..qr.width {
            if qr.is_dark(x, y) {
                let min = origin + egui::vec2(x as f32 * module, y as f32 * module);
                // A hair wider, so neighbours meet without seams.
                let r = egui::Rect::from_min_size(min, egui::vec2(module + 0.4, module + 0.4));
                painter.rect_filled(r, 0.0, theme::QR_DARK);
            }
        }
    }
    response
}

/// An address split into groups of four characters, alternately bright and plain, to
/// compare with the one expected group by group.
fn address_in_groups(ui: &mut Ui, address: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (i, g) in address_groups(address, 4).iter().enumerate() {
            let color = if i % 2 == 0 {
                theme::TEXT_BRIGHT
            } else {
                theme::ACCENT
            };
            ui.label(RichText::new(g).color(color));
        }
    });
}

fn warnings_list(ui: &mut Ui, warnings: &[SendWarning]) {
    for w in warnings {
        match w {
            // Paying another account of the wallet is a transfer, a thing one does on
            // purpose: said, not warned about.
            SendWarning::OwnAddress {
                account,
                same_account: false,
                ..
            } => {
                ui.label(
                    RichText::new(format!(
                        "ℹ A transfer within this wallet: the funds go to {account}"
                    ))
                    .color(theme::TEXT_DIM),
                );
            }
            _ => {
                ui.label(RichText::new(format!("⚠ {}", w.text())).color(theme::WARN));
            }
        }
    }
}

/// A wallet drawn as a billfold with a clasp, the size of a line of text: bright with
/// a filled clasp while open, dim with an empty one while locked.
fn wallet_icon(ui: &mut Ui, open: bool) {
    let h = ui.text_style_height(&egui::TextStyle::Body);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(h * 1.2, h), egui::Sense::hover());
    response.on_hover_text(if open {
        "Open"
    } else {
        "Locked: click to open"
    });
    if !ui.is_rect_visible(rect) {
        return;
    }
    let color = if open { theme::ACCENT } else { theme::TEXT_DIM };
    let stroke = egui::Stroke::new(1.3_f32, color);
    let painter = ui.painter();
    let body = egui::Rect::from_center_size(rect.center(), egui::vec2(h * 1.05, h * 0.72));
    painter.rect_stroke(body, 2.0, stroke, egui::StrokeKind::Middle);
    // The flap the clasp sits on, along the right edge.
    let flap = egui::Rect::from_min_max(
        egui::pos2(
            body.right() - body.width() * 0.38,
            body.center().y - body.height() * 0.2,
        ),
        egui::pos2(body.right(), body.center().y + body.height() * 0.2),
    );
    painter.rect_stroke(flap, 1.5, stroke, egui::StrokeKind::Middle);
    let clasp = egui::pos2(flap.left() + flap.width() * 0.4, flap.center().y);
    if open {
        painter.circle_filled(clasp, 1.6, color);
    } else {
        painter.circle_stroke(clasp, 1.4, egui::Stroke::new(1.0_f32, color));
    }
}

/// The sync chip's text and color, and the whole of an error it had to cut short.
fn sync_chip(sync: &SyncView) -> (String, egui::Color32, Option<String>) {
    match sync {
        SyncView::Synced => ("● synced".into(), theme::OK, None),
        SyncView::NodeSyncing => ("◐ node syncing".into(), theme::WARN, None),
        SyncView::Connecting => ("◌ connecting".into(), theme::WARN, None),
        SyncView::Offline => ("○ offline".into(), theme::TEXT_DIM, None),
        SyncView::NoUtxoIndex => (
            "⚠ the node has no UTXO index".into(),
            theme::ERROR,
            Some("Start the node with --utxoindex: without it the wallet can't track funds".into()),
        ),
        SyncView::Error(e) => {
            let short = if e.chars().count() > SYNC_ERROR_CHARS {
                format!("{}…", e.chars().take(SYNC_ERROR_CHARS).collect::<String>())
            } else {
                e.clone()
            };
            (format!("⚠ {short}"), theme::ERROR, Some(e.clone()))
        }
    }
}

/// What the send form holds, to tell an edit.
fn form_key(f: &SendForm) -> String {
    format!(
        "{:?}|{}|{}|{:?}|{}|{}|{}|{:?}|{}",
        f.outputs,
        f.max,
        f.consolidate,
        f.fee,
        f.custom_rate,
        f.priority_fee,
        f.payload,
        f.coins,
        f.usd
    )
}

fn default_kaspa_dir() -> String {
    dirs_home()
        .map(|h| format!("{h}/.kaspa/"))
        .unwrap_or_default()
}

fn dirs_home() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
}

fn expand_home(path: &str) -> std::path::PathBuf {
    match (path.strip_prefix("~/"), dirs_home()) {
        (Some(rest), Some(home)) => std::path::Path::new(&home).join(rest),
        _ => std::path::PathBuf::from(path),
    }
}
