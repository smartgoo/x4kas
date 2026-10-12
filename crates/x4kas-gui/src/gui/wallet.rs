//! Wallet tab: HD wallets on rusty-kaspa's wallet SDK. A sidebar lists the wallet files
//! (several may be open at once) with each open wallet's keys and accounts; the account
//! on show has an Overview (balances, receive address, xpub, rescan), its derived
//! Addresses (receive and change chains with their paths), its UTXOs (select, freeze,
//! spend), Send (outputs, fee level, coin control, a live preview, a confirmation with
//! the password) and its History. The Receive card makes a payment link with its QR code;
//! keys are backed up (the words shown again, three asked back) from the sidebar; open
//! wallets lock themselves after a time without input or a sleep (`auto_lock`). Sign
//! message signs and verifies; Offline reads, signs and broadcasts PSKBs; labels edit in
//! the tables' Label cells. Every
//! request goes to the controller as a `UiCommand::Wallet`; passwords and mnemonics live
//! only in this tab's dialogs and are zeroized when a dialog closes.

use std::collections::{BTreeMap, BTreeSet};

use eframe::egui::{self, Button, RichText, TextEdit, Ui};
use egui_extras::Column;

use super::theme;
use super::widgets::{
    CARD_GAP, address, address_bare, card, card_overhead, card_with_header, copy_value_of,
    danger_button, kv, kv_grid, kv_with, modal_window, page_table, placeholder, primary_button,
    table_header, table_row_height, transaction_id, weighted_columns,
};
use x4kas_core::app::{ActiveConnection, App};
use x4kas_core::controller::{CommandSender, UiCommand};
use x4kas_core::format::{
    format_sompi_exact, format_usd_exact, format_utc, parse_kas_to_sompi, shorten_middle,
    sompi_to_usd,
};
use x4kas_core::wallet::{
    AccountView, AmountUnit, Chain, CoinControl, CreateWallet, GAP_LIMIT, HistoryKind, KeyView,
    LabelKind, MAX_FEE_RATE, Outpoint, PaymentUri, PrivacyReport, PskbDone, PskbSummary, QrMatrix,
    Secret, SendDraft, SendPreview, SendStatus, SendTarget, SendWarning, SyncView, UtxoRow,
    UtxoState, WalletCommand, address_groups, parse_send_amount, password_problem, zeroize_string,
};
use x4kas_core::watch::validate_address;

const SIDEBAR_WIDTH: f32 = 300.0;
/// Why the public resolver is a privacy risk for a wallet.
const RESOLVER_PRIVACY: &str = "Connected through the public resolver: a public node someone else \
     runs sees every address of your open wallets and can link them to each other and to your IP \
     address. Connect to your own node (started with --utxoindex) for privacy.";
/// Why an unencrypted connection to another machine is a risk for a wallet.
const UNENCRYPTED_NODE: &str = "Connected to a node on another machine without encryption \
     (ws://): anyone on the network path sees your wallets' addresses and can answer in the \
     node's place, showing false balances and history. Use wss:// or a node on this machine.";
/// The side of the receive card's QR code, in points.
const QR_SIZE: f32 = 176.0;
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

fn kas(sompi: u64) -> String {
    format_sompi_exact(sompi as i64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum View {
    #[default]
    Overview,
    Addresses,
    Utxos,
    Send,
    History,
    Message,
    Offline,
}

impl View {
    const ALL: [View; 7] = [
        View::Overview,
        View::Addresses,
        View::Utxos,
        View::Send,
        View::History,
        View::Message,
        View::Offline,
    ];
    fn label(self) -> &'static str {
        match self {
            View::Overview => "Overview",
            View::Addresses => "Addresses",
            View::Utxos => "UTXOs",
            View::Send => "Send",
            View::History => "History",
            View::Message => "Sign message",
            View::Offline => "Offline (PSKB)",
        }
    }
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
    /// The draft last sent for an estimate, and for which wallet.
    estimated: Option<(String, SendDraft)>,
    /// When the form last changed (egui time).
    changed_at: f64,
    generation: u64,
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
    },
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
    #[default]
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
}

#[derive(Default)]
pub struct WalletTab {
    view: View,
    chain_filter: ChainFilter,
    funded_only: bool,
    rescan_depth: String,
    /// Selected UTXOs per (wallet, account).
    selection: BTreeMap<(String, String), BTreeSet<Outpoint>>,
    send: SendForm,
    dialog: Option<Dialog>,
    /// Egui time the fee rates were last asked for.
    fee_rates_at: Option<f64>,
    /// History pages asked for, so a page isn't asked twice.
    history_asked: BTreeSet<(String, String)>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PskbAction {
    Sign,
    Broadcast,
}

fn send(cmd_tx: &CommandSender, cmd: WalletCommand) {
    let _ = cmd_tx.send(UiCommand::Wallet(Box::new(cmd)));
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
        app.wallets.revealed = None;
        app.wallets.generated_mnemonic = None;
        self.locking.extend(app.wallets.open.keys().cloned());
    }

    /// Whether a wallet is open and not being locked.
    fn is_shown(&self, app: &App, file: &str) -> bool {
        app.wallets.open.contains_key(file) && !self.locking.contains(file)
    }

    fn backup_dialog(&mut self, key: &KeyView, index: usize) {
        self.dialog = Some(Dialog::Backup(Box::new(BackupDialog {
            key_id: key.id.clone(),
            key_name: key_name(key, index),
            needs_passphrase: key.has_passphrase,
            ..Default::default()
        })));
    }

    pub fn show(&mut self, ui: &mut Ui, app: &mut App, cmd_tx: &CommandSender, close: bool) {
        if !self.files_asked {
            self.files_asked = true;
            send(cmd_tx, WalletCommand::RefreshFiles);
        }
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
                    .add(primary_button("Create…"))
                    .on_hover_text("A new wallet with a new or imported mnemonic")
                    .clicked()
                {
                    let request = self.next_request();
                    self.dialog = Some(Dialog::Create(Box::new(CreateWizard {
                        words: 24,
                        accounts: "1".into(),
                        request,
                        ..Default::default()
                    })));
                }
                if ui
                    .button("Import file…")
                    .on_hover_text("Copy a .wallet file from kaspa-ng or kaspa-cli (~/.kaspa)")
                    .clicked()
                {
                    self.dialog = Some(Dialog::ImportFile {
                        path: default_kaspa_dir(),
                    });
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
                ui.horizontal(|ui| {
                    wallet_icon(ui, open);
                    let text = RichText::new(f.display_name());
                    let text = if selected {
                        text.color(theme::TEXT_BRIGHT)
                    } else {
                        text
                    };
                    let r = ui.selectable_label(selected && open, text);
                    let r = r.on_hover_text(format!("File: {}.wallet", f.file));
                    if r.clicked() {
                        if open {
                            app.wallets.selected = Some(f.file.clone());
                        } else {
                            self.dialog = Some(Dialog::Open {
                                file: f.file.clone(),
                                password: Pw::default(),
                            });
                        }
                    }
                    if let Some(b) = app.wallets.busy.get(&f.file) {
                        ui.label(RichText::new(b).weak());
                    } else if let Some(w) = app.wallets.open.get(&f.file) {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{} KAS", kas(w.total().mature))).weak(),
                            );
                        });
                    }
                    r.context_menu(|ui| {
                        if open {
                            if ui.button("Close (lock)").clicked() {
                                send(cmd_tx, WalletCommand::Close(f.file.clone()));
                                ui.close();
                            }
                        } else {
                            if ui.button("Open…").clicked() {
                                self.dialog = Some(Dialog::Open {
                                    file: f.file.clone(),
                                    password: Pw::default(),
                                });
                                ui.close();
                            }
                            if ui.button("Delete…").clicked() {
                                self.dialog = Some(Dialog::Delete {
                                    file: f.file.clone(),
                                });
                                ui.close();
                            }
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
            let selected_id = app.wallets.selected_account_of(&file).map(|a| a.id.clone());
            for (i, key) in wallet.keys.iter().enumerate() {
                ui.horizontal(|ui| {
                    let name = key_name(key, i);
                    let r = ui
                        .label(RichText::new(format!("🔑 {name}")).color(theme::LABEL))
                        .on_hover_text(format!(
                            "A BIP32 key (mnemonic){}\n{}\nId: {}\nRight-click to show its recovery phrase or find its used accounts",
                            if key.has_passphrase {
                                ", with a BIP39 passphrase"
                            } else {
                                ""
                            },
                            if key.backed_up {
                                "Recovery phrase backed up"
                            } else {
                                "Recovery phrase NOT backed up"
                            },
                            key.id
                        ));
                    r.context_menu(|ui| {
                        if ui.button("Show recovery phrase…").clicked() {
                            self.backup_dialog(key, i);
                            ui.close();
                        }
                        if ui
                            .button("Find used accounts…")
                            .on_hover_text(
                                "Look on the node for this key's accounts that hold or held \
                                 funds and add those the wallet lacks",
                            )
                            .clicked()
                        {
                            self.dialog = Some(Dialog::FindAccounts {
                                key_id: key.id.clone(),
                                needs_passphrase: key.has_passphrase,
                                password: Pw::default(),
                                passphrase: Pw::default(),
                            });
                            ui.close();
                        }
                    });
                    if !key.backed_up
                        && ui
                            .small_button(RichText::new("⚠ Back up").color(theme::WARN))
                            .on_hover_text("Its recovery phrase isn't backed up yet")
                            .clicked()
                    {
                        self.backup_dialog(key, i);
                    }
                    if ui
                        .small_button("+ Account")
                        .on_hover_text("A new HD account on this key, at the next BIP44 index")
                        .clicked()
                    {
                        let index = wallet
                            .accounts
                            .iter()
                            .filter(|a| a.key_id.as_deref() == Some(key.id.as_str()))
                            .filter_map(|a| a.account_index)
                            .max()
                            .map_or(0, |m| m + 1);
                        self.dialog = Some(Dialog::NewAccount {
                            key_id: key.id.clone(),
                            needs_passphrase: key.has_passphrase,
                            name: String::new(),
                            index,
                            password: Pw::default(),
                            passphrase: Pw::default(),
                        });
                    }
                });
                for a in wallet
                    .accounts
                    .iter()
                    .filter(|a| a.key_id.as_deref() == Some(key.id.as_str()))
                {
                    self.account_row(ui, app, &file, a, selected_id.as_deref());
                }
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
            ui.horizontal(|ui| {
                if ui
                    .small_button("+ Key…")
                    .on_hover_text("Add another mnemonic to this wallet")
                    .clicked()
                {
                    self.dialog = Some(Dialog::AddKey {
                        mnemonic: Pw::default(),
                        use_passphrase: false,
                        passphrase: Pw::default(),
                        password: Pw::default(),
                        accounts: "1".into(),
                    });
                }
                if ui
                    .small_button("+ Watch-only…")
                    .on_hover_text("Follow an account by its extended public key")
                    .clicked()
                {
                    self.dialog = Some(Dialog::ImportXpub {
                        name: String::new(),
                        xpub: String::new(),
                        password: Pw::default(),
                    });
                }
            });
        });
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
            let r = ui.selectable_label(is, a.display_name());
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
            }
            r.context_menu(|ui| {
                if ui.button("Rename…").clicked() {
                    self.dialog = Some(Dialog::RenameAccount {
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
                    .map(|b| kas(b.mature))
                    .unwrap_or_else(|| "—".into());
                ui.label(RichText::new(b).weak());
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
            card(ui, "Wallet", |ui| {
                placeholder(ui, "Open a wallet in the list, or create one.");
                ui.add_space(ui.text_style_height(&egui::TextStyle::Body));
                ui.label(
                    RichText::new(
                        "Wallets are HD (BIP32/BIP44) built using rusty-kaspa's wallet SDK, stored \
                         encrypted in ~/.x4kas/wallets/",
                    )
                    .weak(),
                );
            });
            return;
        };
        let wallet = app.wallets.open[&file].clone();
        // Header: the wallet, its sync state and actions.
        card_with_header(
            ui,
            &format!("Wallet: {}", wallet.file.display_name()),
            self,
            |ui, this| {
                ui.menu_button("⋯", |ui| {
                    if ui.button("Rename…").clicked() {
                        this.dialog = Some(Dialog::RenameWallet {
                            title: wallet.file.display_name().to_string(),
                            password: Pw::default(),
                        });
                        ui.close();
                    }
                    if ui.button("Change password…").clicked() {
                        this.dialog = Some(Dialog::ChangePassword {
                            old: Pw::default(),
                            new: Pw::default(),
                            again: Pw::default(),
                        });
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .button("Import labels (BIP329)…")
                        .on_hover_text("Labels from Sparrow, Electrum or another x4kas")
                        .clicked()
                    {
                        this.dialog = Some(Dialog::ImportLabels {
                            path: String::new(),
                        });
                        ui.close();
                    }
                    if ui
                        .button("Export labels (BIP329)")
                        .on_hover_text(
                            "Address, transaction and output labels, under ~/.x4kas/exports/",
                        )
                        .clicked()
                    {
                        send(cmd_tx, WalletCommand::ExportLabels(file.clone()));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Close (lock)").clicked() {
                        send(cmd_tx, WalletCommand::Close(file.clone()));
                        ui.close();
                    }
                });
            },
            |ui, this| {
                ui.horizontal(|ui| {
                    let (text, color) = sync_chip(&wallet.sync);
                    ui.label(RichText::new(text).color(color));
                    if app.connection == ActiveConnection::Resolver {
                        ui.label(RichText::new("| public node ⚠").color(theme::WARN))
                            .on_hover_text(RESOLVER_PRIVACY);
                    }
                });
                ui.label(RichText::new(&wallet.network).weak());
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
                    for v in View::ALL {
                        if ui.selectable_label(this.view == v, v.label()).clicked() {
                            this.view = v;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let t = wallet.total();
                        ui.label(kas_usd(app, t.mature));
                        ui.label(RichText::new("Total").color(theme::LABEL));
                    });
                });
            },
        );
        ui.add_space(CARD_GAP);
        let Some(account) = app.wallets.selected_account_of(&file).cloned() else {
            card(ui, "Account", |ui| {
                placeholder(ui, "This wallet has no account yet: add one in the list.")
            });
            return;
        };
        match self.view {
            View::Overview => self.overview(ui, app, cmd_tx, &file, &account),
            View::Addresses => self.addresses(ui, cmd_tx, &file, &account, table_height),
            View::Utxos => self.utxos(ui, app, cmd_tx, &file, &account, table_height),
            View::Send => self.send_view(ui, app, cmd_tx, &file, &account),
            View::History => self.history(ui, app, cmd_tx, &file, &account, table_height),
            View::Message => self.message_view(ui, app, cmd_tx, &file, &account),
            View::Offline => self.offline_view(ui, app, cmd_tx, &file, &account),
        }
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
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("⚠ {note}")).color(theme::WARN));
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
    ) {
        weighted_columns(ui, [1.0, 1.0], 380.0, |[left, right]| {
            card(left, "Balance", |ui| {
                kv_grid(ui, "wallet_balance", |ui| {
                    let b = a.balance;
                    kv(
                        ui,
                        "Spendable",
                        b.map(|b| kas_usd(app, b.mature)).unwrap_or("—".into()),
                    );
                    kv(
                        ui,
                        "Pending",
                        b.map(|b| kas_usd(app, b.pending)).unwrap_or("—".into()),
                    );
                    kv(
                        ui,
                        "Outgoing",
                        b.map(|b| format!("{} KAS", kas(b.outgoing)))
                            .unwrap_or("—".into()),
                    );
                    kv(
                        ui,
                        "UTXOs",
                        b.map(|b| {
                            format!(
                                "{} mature | {} pending | {} stasis",
                                b.mature_utxos, b.pending_utxos, b.stasis_utxos
                            )
                        })
                        .unwrap_or("—".into()),
                    );
                    let frozen: u64 = a.utxos.iter().filter(|u| u.frozen).map(|u| u.amount).sum();
                    kv(ui, "Frozen", format!("{} KAS", kas(frozen)));
                });
            });
            card(right, "Receive", |ui| {
                // The newest receive address, or an earlier one picked to hand out again.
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
                let shown = match picked {
                    Some((i, r)) => Some((Some(i), r.to_string())),
                    None => a.receive_address.clone().map(|r| (None, r)),
                };
                match shown {
                    Some((index, r)) => {
                        address_bare(ui, &r);
                        if let Some(i) = index {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("receive address at idx").weak());
                                let mut chosen = i;
                                egui::ComboBox::from_id_salt(("receive_index", &key))
                                    .selected_text(i.to_string())
                                    .width(60.0)
                                    .show_ui(ui, |ui| {
                                        for (x, _) in derived.iter().rev() {
                                            ui.selectable_value(&mut chosen, *x, x.to_string());
                                        }
                                    })
                                    .response
                                    .on_hover_text(
                                        "Hand out an address derived before; New address derives \
                                         the next one",
                                    );
                                if chosen != i {
                                    self.receive_index.insert(key.clone(), chosen);
                                }
                            });
                        }
                        self.payment_request(ui, &r);
                    }
                    None => placeholder(ui, "—"),
                }
                if a.receive_gap > GAP_LIMIT {
                    ui.label(
                        RichText::new(format!(
                            "⚠ The last {} receive addresses were never used. Wallets that stop \
                             scanning after {GAP_LIMIT} empty addresses won't find funds sent past \
                             them when the words are restored: hand out an unused address again \
                             rather than a new one.",
                            a.receive_gap
                        ))
                        .color(theme::WARN),
                    );
                }
                ui.horizontal(|ui| {
                    let enabled = a.is_hd() || a.watch_only;
                    let hover = if a.receive_gap >= GAP_LIMIT {
                        format!(
                            "Derive the next receive address. {} unused ones already lead up to it: \
                             past {GAP_LIMIT}, other wallets may not find funds sent there.",
                            a.receive_gap
                        )
                    } else {
                        "Derive the next receive address".to_string()
                    };
                    if ui
                        .add_enabled(enabled, Button::new("New address"))
                        .on_hover_text(hover)
                        .clicked()
                    {
                        self.receive_index.remove(&(file.to_string(), a.id.clone()));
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
        });
        ui.add_space(CARD_GAP);
        card(ui, "Account", |ui| {
            kv_grid(ui, "wallet_account", |ui| {
                kv(ui, "Name", a.display_name());
                kv(ui, "Kind", a.kind_label());
                if let Some(i) = a.account_index {
                    kv(ui, "Path", format!("m/44'/111111'/{i}'"));
                }
                kv(
                    ui,
                    "Addresses",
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
                        .map(|x| format!(" (idx: {})", x.index))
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
                        copy_value_of(
                            ui,
                            &shorten_middle(x, 40),
                            x,
                            "Copy the xpub (watch-only use elsewhere)",
                        )
                    });
                }
                kv(ui, "Id", &a.id);
            });
            ui.add_space(6.0);
            self.rescan_row(ui, app, cmd_tx, file, a);
        });
    }

    /// A payment request for the receive address: an optional amount and message, the
    /// `kaspa:` link they make and its QR code.
    fn payment_request(&mut self, ui: &mut Ui, address: &str) {
        ui.add_space(6.0);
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
            message: Some(self.request_message.trim().to_string()),
        }
        .to_uri();
        if self.qr.as_ref().is_none_or(|(t, _)| *t != uri) {
            let qr = QrMatrix::encode(&uri).map_err(|e| format!("{e:#}"));
            self.qr = Some((uri.clone(), qr));
        }
        let valid = amount.is_ok();
        ui.horizontal_top(|ui| {
            // No code, and no link, for an amount that doesn't read: one without the
            // amount would ask for nothing.
            match self.qr.as_ref().map(|(_, q)| q).filter(|_| valid) {
                Some(Ok(qr)) => {
                    qr_code(ui, qr, QR_SIZE).on_hover_text(if uri == address {
                        "The receive address as a QR code"
                    } else {
                        "The payment link as a QR code"
                    });
                }
                Some(Err(e)) => {
                    ui.label(RichText::new(e).color(theme::ERROR));
                }
                None => {}
            }
            ui.vertical(|ui| {
                ui.label(RichText::new("Request an amount (optional)").color(theme::LABEL));
                ui.horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(&mut self.request_amount)
                            .hint_text("KAS")
                            .desired_width(110.0),
                    );
                    ui.label("KAS");
                });
                ui.add(
                    TextEdit::singleline(&mut self.request_message)
                        .hint_text("message")
                        .desired_width(170.0),
                );
                if let Err(e) = &amount {
                    ui.label(RichText::new(e).color(theme::ERROR));
                }
                if valid && uri != address {
                    copy_value_of(ui, &shorten_middle(&uri, 28), &uri, "Copy the payment link");
                }
            });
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
        ui.horizontal(|ui| {
            let busy = app.wallets.busy.get(file).cloned();
            let connected = app.wallets.open.get(file).is_some_and(|w| matches!(w.sync, SyncView::Synced | SyncView::NodeSyncing));
            if ui
                .add_enabled(busy.is_none() && connected, Button::new("Rescan"))
                .on_hover_text("Scan for funds past the last used address by the gap window (8 empty addresses)")
                .clicked()
            {
                send(cmd_tx, WalletCommand::Rescan { file: file.into(), account: a.id.clone(), window: None, depth: None });
            }
            ui.label("or to index");
            ui.add(TextEdit::singleline(&mut self.rescan_depth).desired_width(60.0).hint_text("e.g. 200"));
            let depth = self.rescan_depth.trim().parse::<u32>().ok();
            if ui
                .add_enabled(busy.is_none() && connected && depth.is_some(), Button::new("Deep scan"))
                .on_hover_text("Derive and scan both chains up to this index (for a wallet used with a wide gap)")
                .clicked()
            {
                send(cmd_tx, WalletCommand::Rescan { file: file.into(), account: a.id.clone(), window: None, depth });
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
                    if ui.add_enabled(hd, Button::new("New receive")).clicked() {
                        send(
                            cmd_tx,
                            WalletCommand::NewAddress {
                                file: file.into(),
                                account: a.id.clone(),
                                chain: Chain::Receive,
                            },
                        );
                    }
                    if ui.add_enabled(hd, Button::new("New change")).clicked() {
                        send(
                            cmd_tx,
                            WalletCommand::NewAddress {
                                file: file.into(),
                                account: a.id.clone(),
                                chain: Chain::Change,
                            },
                        );
                    }
                    ui.label(RichText::new(format!("{} shown", rows.len())).weak());
                });
                let row_height = table_row_height(ui);
                let table = page_table(ui, height)
                    .column(Column::auto().at_least(60.0))
                    .column(Column::auto().at_least(40.0))
                    .column(Column::auto().at_least(150.0))
                    .column(Column::remainder().at_least(200.0))
                    .column(Column::auto().at_least(90.0))
                    .column(Column::auto().at_least(40.0))
                    .column(Column::auto().at_least(40.0))
                    .column(Column::auto().at_least(120.0))
                    .column(Column::auto().at_least(24.0));
                table_header(
                    table,
                    &[
                        "Chain", "Index", "Path", "Address", "Balance", "UTXOs", "Used", "Label",
                        "",
                    ],
                )
                .body(|body| {
                    body.rows(row_height, rows.len(), |mut row| {
                        let r = rows[row.index()];
                        row.col(|ui| {
                            ui.label(r.chain.label());
                        });
                        row.col(|ui| {
                            ui.label(r.index.to_string());
                        });
                        row.col(|ui| {
                            ui.label(RichText::new(&r.path).weak());
                        });
                        row.col(|ui| address_bare(ui, &r.address));
                        row.col(|ui| {
                            ui.label(if r.balance > 0 {
                                kas(r.balance)
                            } else {
                                "—".into()
                            });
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
                                this.dialog = Some(Dialog::Label {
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
                                if ui.button("Label…").clicked() {
                                    this.dialog = Some(Dialog::Label {
                                        kind: LabelKind::Address,
                                        key: r.address.clone(),
                                        text: r.label.clone().unwrap_or_default(),
                                    });
                                    ui.close();
                                }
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
        let key = (file.to_string(), a.id.clone());
        // Forget selected outpoints that are gone.
        let present: BTreeSet<Outpoint> = a.utxos.iter().map(|u| u.outpoint.clone()).collect();
        let selection = self.selection.entry(key.clone()).or_default();
        selection.retain(|o| present.contains(o));
        let selected_total: u64 = a
            .utxos
            .iter()
            .filter(|u| selection.contains(&u.outpoint))
            .map(|u| u.amount)
            .sum();
        let n = selection.len();
        let mut go_send: Option<CoinMode> = None;
        card(ui, "UTXOs", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("{n} selected | {} KAS", kas(selected_total)));
                if ui.button("Select spendable").clicked() {
                    let sel = self.selection.entry(key.clone()).or_default();
                    for u in a
                        .utxos
                        .iter()
                        .filter(|u| u.state == UtxoState::Mature && !u.frozen)
                    {
                        sel.insert(u.outpoint.clone());
                    }
                }
                if ui.add_enabled(n > 0, Button::new("Clear")).clicked() {
                    self.selection.entry(key.clone()).or_default().clear();
                }
                ui.separator();
                let watch = a.watch_only;
                if ui
                    .add_enabled(n > 0 && !watch, Button::new("Send exactly these…"))
                    .on_hover_text("Open Send with only these as inputs")
                    .clicked()
                {
                    go_send = Some(CoinMode::Exactly);
                }
                if ui
                    .add_enabled(n > 0 && !watch, Button::new("Spend these first…"))
                    .on_hover_text("Open Send using these first, then automatic selection")
                    .clicked()
                {
                    go_send = Some(CoinMode::Prefer);
                }
                if ui
                    .add_enabled(n > 0 && !watch, Button::new("Consolidate…"))
                    .on_hover_text("Compound these into one UTXO on the account's change address")
                    .clicked()
                {
                    self.send = SendForm {
                        consolidate: true,
                        coins: CoinMode::Exactly,
                        ..Default::default()
                    };
                    self.view = View::Send;
                }
                ui.separator();
                let sel: Vec<Outpoint> = self
                    .selection
                    .get(&key)
                    .map(|s| s.iter().cloned().collect())
                    .unwrap_or_default();
                if ui
                    .add_enabled(n > 0, Button::new("Freeze"))
                    .on_hover_text("Automatic selection won't spend them")
                    .clicked()
                {
                    send(
                        cmd_tx,
                        WalletCommand::Freeze {
                            file: file.into(),
                            account: a.id.clone(),
                            outpoints: sel.clone(),
                            frozen: true,
                        },
                    );
                }
                if ui.add_enabled(n > 0, Button::new("Unfreeze")).clicked() {
                    send(
                        cmd_tx,
                        WalletCommand::Freeze {
                            file: file.into(),
                            account: a.id.clone(),
                            outpoints: sel,
                            frozen: false,
                        },
                    );
                }
            });
            if a.utxos_truncated {
                ui.label(RichText::new("Only the newest UTXOs are listed").color(theme::WARN));
            }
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
            let shown = shown_utxos(a, &self.utxo_filter, self.utxo_state, self.utxo_sort);
            let daa = app.wallets.open.get(file).and_then(|w| w.daa_score);
            let row_height = table_row_height(ui);
            let table = page_table(ui, height)
                .column(Column::auto().at_least(24.0))
                .column(Column::auto().at_least(220.0))
                .column(Column::remainder().at_least(200.0))
                .column(Column::auto().at_least(70.0))
                .column(Column::auto().at_least(100.0))
                .column(Column::auto().at_least(70.0))
                .column(Column::auto().at_least(70.0))
                .column(Column::auto().at_least(80.0))
                .column(Column::auto().at_least(100.0));
            let selection = self.selection.entry(key.clone()).or_default();
            let mut edit_label: Option<(String, Option<String>)> = None;
            table_header(
                table,
                &[
                    "", "Outpoint", "Address", "Chain", "Amount", "USD", "Age", "State", "Label",
                ],
            )
            .body(|body| {
                body.rows(row_height, shown.len(), |mut row| {
                    let u = shown[row.index()];
                    row.col(|ui| {
                        let mut on = selection.contains(&u.outpoint);
                        if ui.checkbox(&mut on, "").changed() {
                            if on {
                                selection.insert(u.outpoint.clone());
                            } else {
                                selection.remove(&u.outpoint);
                            }
                        }
                    });
                    row.col(|ui| {
                        transaction_id(ui, &u.outpoint.txid);
                        ui.label(RichText::new(format!(":{}", u.outpoint.index)).weak());
                    });
                    row.col(|ui| address(ui, &u.address));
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
                    row.col(|ui| {
                        ui.label(RichText::new(usd(app, u.amount).unwrap_or("—".into())).weak());
                    });
                    row.col(|ui| {
                        match daa.map(|d| d.saturating_sub(u.block_daa_score)) {
                            Some(c) => ui.label(age_text(c)).on_hover_text(format!(
                                "{} confirmations (DAA score {})",
                                x4kas_core::format::format_number(c),
                                u.block_daa_score
                            )),
                            None => ui.label(RichText::new(u.block_daa_score.to_string()).weak()),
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
                                .on_hover_text("A coinbase output");
                        }
                    });
                    row.col(|ui| {
                        if label_cell(ui, u.label.as_deref()) {
                            edit_label = Some((u.outpoint.to_string(), u.label.clone()));
                        }
                    });
                });
            });
            ui.label(
                RichText::new(format!("{} of {} UTXOs shown", shown.len(), a.utxos.len())).weak(),
            );
            if let Some((key, text)) = edit_label {
                self.dialog = Some(Dialog::Label {
                    kind: LabelKind::Output,
                    key,
                    text: text.unwrap_or_default(),
                });
            }
        });
        if let Some(mode) = go_send {
            self.send = SendForm {
                coins: mode,
                ..Default::default()
            };
            self.view = View::Send;
        }
    }

    fn send_view(
        &mut self,
        ui: &mut Ui,
        app: &App,
        cmd_tx: &CommandSender,
        file: &str,
        a: &AccountView,
    ) {
        let now = ui.input(|i| i.time);
        if self.fee_rates_at.is_none_or(|t| now - t > FEE_RATES_EVERY) {
            self.fee_rates_at = Some(now);
            send(cmd_tx, WalletCommand::FeeRates);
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
        let mut errors: Vec<String> = Vec::new();

        card(ui, "Send", |ui| {
            if a.watch_only {
                ui.label(
                    RichText::new(
                        "A watch-only account can't sign: make an unsigned PSKB here, sign it on \
                         the machine with the key, and broadcast it from Offline (PSKB).",
                    )
                    .color(theme::WARN),
                );
            }
            ui.checkbox(
                &mut self.send.consolidate,
                "Consolidate: send everything selected back to this account",
            )
            .on_hover_text("Compound UTXOs into one on the account's change address");
            if !self.send.consolidate {
                let multiple = self.send.outputs.len() > 1;
                let mut remove = None;
                let mut link_amount = false;
                for (i, (to, amount)) in self.send.outputs.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("To").color(theme::LABEL));
                        ui.add(
                            TextEdit::singleline(to)
                                .hint_text("kaspa:… address or payment link")
                                .desired_width(430.0),
                        );
                        ui.label(RichText::new("Amount").color(theme::LABEL));
                        let max = self.send.max && !multiple;
                        ui.add_enabled(
                            !max,
                            TextEdit::singleline(amount)
                                .hint_text(if self.send.usd { "USD" } else { "KAS" })
                                .desired_width(120.0),
                        );
                        if !max && !amount.trim().is_empty() {
                            let unit = amount_unit(app, self.send.usd);
                            let sompi = parse_send_amount(amount, unit).ok();
                            let other = if self.send.usd {
                                sompi.map(|s| format!("≈ {} KAS", kas(s)))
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
                    // A pasted payment link fills the address and, when it has one, the
                    // amount: in KAS, so not while amounts are typed in USD (the link
                    // stays as pasted until that's turned off).
                    if to.contains('?') {
                        match PaymentUri::parse(to) {
                            Ok(uri) if uri.amount.is_some() && self.send.usd => {
                                errors.push(format!(
                                    "output {}: the payment link names its amount in KAS: turn off \
                                     \"Amounts in USD\" to use it",
                                    i + 1
                                ));
                            }
                            Ok(uri) => {
                                *to = uri.address;
                                if let Some(v) = uri.amount {
                                    *amount = kas(v);
                                    link_amount = true;
                                }
                            }
                            Err(e) => errors.push(format!("output {}: {e:#}", i + 1)),
                        }
                    }
                    if !to.trim().is_empty()
                        && !to.contains('?')
                        && let Err(e) = validate_address(to, &network)
                    {
                        errors.push(format!("output {}: {e}", i + 1));
                    }
                }
                if let Some(i) = remove {
                    self.send.outputs.remove(i);
                }
                // A link's amount is what it asks for: never "everything".
                if link_amount {
                    self.send.max = false;
                }
                ui.horizontal(|ui| {
                    if ui.small_button("+ Output").clicked() {
                        self.send.outputs.push((String::new(), String::new()));
                        self.send.max = false;
                    }
                    ui.add_enabled_ui(self.send.outputs.len() == 1, |ui| {
                        ui.checkbox(&mut self.send.max, "Max")
                            .on_hover_text("Everything the inputs hold, minus the fees");
                    });
                    let price = app.market_data.as_ref().map(|m| m.price_usd).unwrap_or(0.0);
                    ui.add_enabled_ui(price > 0.0, |ui| {
                        ui.checkbox(&mut self.send.usd, "Amounts in USD").on_hover_text(
                            "Type the amounts in dollars: converted at CoinGecko's price, which \
                             moves until you send",
                        );
                    });
                    if self.send.usd && price > 0.0 {
                        ui.label(
                            RichText::new(format!("1 KAS = {}", format_usd_exact(price))).weak(),
                        );
                    }
                });
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Fee").color(theme::LABEL));
                let rates = app.wallets.fee_rates;
                let fmt = |r: Option<f64>| r.map(|r| format!(" ({r:.2})")).unwrap_or_default();
                ui.radio_value(
                    &mut self.send.fee,
                    FeeChoice::Low,
                    format!("Low{}", fmt(rates.map(|r| r.low))),
                );
                ui.radio_value(
                    &mut self.send.fee,
                    FeeChoice::Normal,
                    format!("Normal{}", fmt(rates.map(|r| r.normal))),
                );
                ui.radio_value(
                    &mut self.send.fee,
                    FeeChoice::Priority,
                    format!("Priority{}", fmt(rates.map(|r| r.priority))),
                );
                ui.radio_value(&mut self.send.fee, FeeChoice::Custom, "Custom");
                if self.send.fee == FeeChoice::Custom {
                    ui.add(
                        TextEdit::singleline(&mut self.send.custom_rate)
                            .hint_text("sompi/gram")
                            .desired_width(80.0),
                    );
                }
            })
            .response
            .on_hover_text("Fee rates in sompi per gram of mass, from the node's estimate");
            ui.horizontal(|ui| {
                ui.label(RichText::new("Priority fee").color(theme::LABEL));
                ui.add(
                    TextEdit::singleline(&mut self.send.priority_fee)
                        .hint_text("0 KAS")
                        .desired_width(100.0),
                );
                ui.label(RichText::new("Payload").color(theme::LABEL));
                ui.add(
                    TextEdit::singleline(&mut self.send.payload)
                        .hint_text("optional text")
                        .desired_width(220.0),
                );
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Inputs").color(theme::LABEL));
                ui.radio_value(&mut self.send.coins, CoinMode::Auto, "Automatic")
                    .on_hover_text("The SDK picks from the spendable UTXOs that aren't frozen");
                ui.add_enabled_ui(!selection.is_empty(), |ui| {
                    ui.radio_value(
                        &mut self.send.coins,
                        CoinMode::Exactly,
                        "Exactly the selected",
                    )
                    .on_hover_text("Only the UTXOs selected on the UTXOs view (frozen ones too)");
                    ui.radio_value(&mut self.send.coins, CoinMode::Prefer, "Selected first")
                        .on_hover_text(
                            "The selected UTXOs, then automatic selection over the rest",
                        );
                });
                if ui
                    .link(format!(
                        "{} selected ({} KAS)",
                        selection.len(),
                        kas(selected_total)
                    ))
                    .on_hover_text("Pick UTXOs")
                    .clicked()
                {
                    self.view = View::Utxos;
                }
            });
            if selection.is_empty() && self.send.coins != CoinMode::Auto {
                self.send.coins = CoinMode::Auto;
            }
        });

        // The draft and its estimate.
        let draft = self.draft(app, a, &selection, &mut errors);
        let after = form_key(&self.send);
        if before != after {
            self.send.changed_at = now;
        }
        if let Some(d) = &draft {
            let stale = self
                .send
                .estimated
                .as_ref()
                .is_none_or(|(f, e)| f != file || e != d);
            let sending = matches!(app.wallets.send.get(file), Some(SendStatus::Sending { .. }));
            if stale && !sending && now - self.send.changed_at > ESTIMATE_DEBOUNCE {
                self.send.generation += 1;
                self.send.estimated = Some((file.to_string(), d.clone()));
                send(
                    cmd_tx,
                    WalletCommand::Estimate {
                        file: file.into(),
                        draft: d.clone(),
                        generation: self.send.generation,
                    },
                );
            } else if stale {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(200));
            }
        }
        ui.add_space(CARD_GAP);
        let status = app.wallets.send.get(file).cloned().unwrap_or_default();
        let mut review: Option<SendPreview> = None;
        let mut make_pskb: Option<SendPreview> = None;
        card(ui, "Preview", |ui| {
            for e in &errors {
                ui.label(RichText::new(e).color(theme::ERROR));
            }
            let fresh = draft.as_ref().is_some_and(|d| {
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
                    kv_grid(ui, "wallet_preview", |ui| {
                        kv(ui, "Amount", kas_usd(app, p.amount));
                        kv(ui, "Fees", kas_usd(app, p.fees));
                        kv(ui, "Total", kas_usd(app, p.amount.saturating_add(p.fees)));
                        kv(ui, "Inputs", format!("{} UTXOs", p.utxos));
                        kv(ui, "Mass", p.mass.to_string());
                        if let Some(t) = p.selected_total {
                            kv(ui, "Selected inputs hold", format!("{} KAS", kas(t)));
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
                                 (Offline (PSKB) view)",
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
                SendStatus::Sent {
                    txids,
                    fees,
                    amount,
                } => {
                    ui.label(
                        RichText::new(format!(
                            "Sent {} KAS, fees {} KAS",
                            kas(*amount),
                            kas(*fees)
                        ))
                        .color(theme::OK),
                    );
                    for t in txids {
                        transaction_id(ui, t);
                    }
                    if ui.button("New send").clicked() {
                        self.send = SendForm::default();
                    }
                }
                SendStatus::Failed(e) => {
                    ui.label(RichText::new(format!("The send failed: {e}")).color(theme::ERROR));
                }
                SendStatus::PartlySent { txids, error } => {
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
                    }
                }
                _ if draft.is_none() => placeholder(ui, "Fill in a destination and an amount"),
                _ => placeholder(ui, "Estimating…"),
            }
        });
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
            self.dialog = Some(Dialog::ConfirmSend {
                file: file.to_string(),
                draft: d,
                preview: Box::new(preview),
                password: Pw::default(),
                passphrase: Pw::default(),
                needs_passphrase,
            });
        }
    }

    /// The form as a draft, or `None` (with the reasons in `errors`) while incomplete.
    fn draft(
        &self,
        app: &App,
        a: &AccountView,
        selection: &[Outpoint],
        errors: &mut Vec<String>,
    ) -> Option<SendDraft> {
        let f = &self.send;
        let fee_rate = match f.fee {
            FeeChoice::Custom => match f.custom_rate.trim() {
                "" => None,
                s => match s.parse::<f64>() {
                    Ok(r) if r.is_finite() && (1.0..=MAX_FEE_RATE).contains(&r) => Some(r),
                    _ => {
                        errors.push(format!(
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
                    errors.push("Waiting for the node's fee estimate".into());
                    return None;
                }
            },
        };
        let priority_fee = match f.priority_fee.trim() {
            "" => 0,
            s => match parse_kas_to_sompi(s) {
                Some(v) if v >= 0 => v as u64,
                _ => {
                    errors.push("The priority fee isn't a KAS amount".into());
                    return None;
                }
            },
        };
        let coins = match f.coins {
            CoinMode::Auto => CoinControl::Auto,
            CoinMode::Exactly => CoinControl::Exactly(selection.to_vec()),
            CoinMode::Prefer => CoinControl::Prefer(selection.to_vec()),
        };
        let target = if f.consolidate {
            SendTarget::Consolidate
        } else if f.max && f.outputs.len() == 1 {
            let to = f.outputs[0].0.trim();
            if to.is_empty() || !errors.is_empty() {
                return None;
            }
            SendTarget::Max(to.to_string())
        } else {
            let mut outputs = Vec::new();
            let unit = amount_unit(app, f.usd);
            for (i, (to, amount)) in f.outputs.iter().enumerate() {
                if to.trim().is_empty() || amount.trim().is_empty() {
                    return None;
                }
                match parse_send_amount(amount, unit) {
                    Ok(v) => outputs.push((to.trim().to_string(), v)),
                    Err(e) => {
                        errors.push(format!("output {}: {e}", i + 1));
                        return None;
                    }
                }
            }
            if !errors.is_empty() {
                return None;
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
        let key = (file.to_string(), a.id.clone());
        if app.wallets.notice_seq != self.history_seq {
            self.history_seq = app.wallets.notice_seq;
            self.history_asked.clear();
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
        let page = app.wallets.history.get(&key).cloned().unwrap_or_default();
        let needs_passphrase = needs_passphrase(app, file, a);
        card_with_header(
            ui,
            "History",
            self,
            |ui, _| {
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
                if let Some(e) = &page.error {
                    ui.label(RichText::new(e).color(theme::ERROR));
                }
                let row_height = table_row_height(ui);
                let table = page_table(ui, height)
                    .column(Column::auto().at_least(150.0))
                    .column(Column::auto().at_least(80.0))
                    .column(Column::auto().at_least(110.0))
                    .column(Column::auto().at_least(90.0))
                    .column(Column::remainder().at_least(200.0))
                    .column(Column::auto().at_least(110.0))
                    .column(Column::auto().at_least(70.0));
                table_header(
                    table,
                    &["Time", "Kind", "Amount", "Fees", "Transaction", "Label", ""],
                )
                .body(|body| {
                    body.rows(row_height, page.rows.len(), |mut row| {
                        let r = &page.rows[row.index()];
                        row.col(|ui| {
                            let t = r
                                .time_ms
                                .map(format_utc)
                                .unwrap_or_else(|| format!("DAA {}", r.block_daa_score));
                            ui.label(t);
                        });
                        row.col(|ui| {
                            ui.label(r.kind.label());
                        });
                        row.col(|ui| {
                            let (sign, color) = if r.kind.is_incoming() {
                                ("+", theme::OK)
                            } else {
                                ("−", theme::TEXT)
                            };
                            ui.label(RichText::new(format!("{sign}{}", kas(r.value))).color(color));
                        });
                        row.col(|ui| {
                            ui.label(r.fees.map(kas).unwrap_or_else(|| "—".into()));
                        });
                        row.col(|ui| transaction_id(ui, &r.txid));
                        row.col(|ui| {
                            if label_cell(ui, r.label.as_deref()) {
                                this.dialog = Some(Dialog::Label {
                                    kind: LabelKind::Transaction,
                                    key: r.txid.clone(),
                                    text: r.label.clone().unwrap_or_default(),
                                });
                            }
                        });
                        row.col(|ui| {
                            let outgoing =
                                matches!(r.kind, HistoryKind::Outgoing | HistoryKind::TransferOut);
                            if outgoing
                                && !a.watch_only
                                && ui
                                    .small_button("Speed up…")
                                    .on_hover_text(
                                        "Still unconfirmed? Replace it with a higher fee (RBF)",
                                    )
                                    .clicked()
                            {
                                this.dialog = Some(Dialog::SpeedUp {
                                    account: a.id.clone(),
                                    txid: r.txid.clone(),
                                    rate: app
                                        .wallets
                                        .fee_rates
                                        .map(|f| format!("{:.2}", f.priority.max(1.0) * 2.0))
                                        .unwrap_or_else(|| "2".into()),
                                    password: Pw::default(),
                                    passphrase: Pw::default(),
                                    needs_passphrase,
                                    estimated: None,
                                });
                            }
                        });
                    });
                });
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} of {} records", page.rows.len(), page.total))
                            .weak(),
                    );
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
                ui.label(
                    RichText::new(
                        "Proves you control an address: the signature checks against the \
                         address alone.",
                    )
                    .weak(),
                );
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
                        .hint_text("kaspa:… address")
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
            ui.label(
                RichText::new(
                    "1. Make the unsigned bundle from Send (a watch-only account can). \
                     2. On the machine with the key, open the same wallet, paste it here, read it \
                     and sign. 3. Back online, paste the signed bundle, read it and broadcast it.",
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
            self.dialog = Some(Dialog::PskbConfirm {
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
        let window = |title: &str| {
            egui::Window::new(title.to_string())
                .id(egui::Id::new("wallet_dialog"))
                .resizable(false)
                .default_width(460.0)
        };
        match &mut dialog {
            Dialog::Open { file: f, password } => {
                let title = format!("Open {f}");
                keep = modal_window(ctx, window(&title), close, |ui| {
                    ui.label("The wallet's password:");
                    let r = password_field(ui, password, "password");
                    r.request_focus();
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.horizontal(|ui| {
                        if (ui
                            .add_enabled(!password.is_empty(), primary_button("Open"))
                            .clicked()
                            || enter)
                            && !password.is_empty()
                        {
                            send(
                                cmd_tx,
                                WalletCommand::Open {
                                    file: f.clone(),
                                    secret: password.take(),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }) && keep;
            }
            Dialog::Create(w) => {
                keep = modal_window(ctx, window("Create a wallet"), close, |ui| {
                    keep = self.create_wizard(ui, app, cmd_tx, w);
                }) && keep;
                if !keep {
                    app.wallets.generated_mnemonic = None;
                    app.wallets.discovery = None;
                }
            }
            Dialog::ImportFile { path } => {
                keep = modal_window(ctx, window("Import a wallet file"), close, |ui| {
                    ui.label("A .wallet file from kaspa-ng or kaspa-cli; it is copied, then opens with its own password.");
                    ui.add(TextEdit::singleline(path).desired_width(420.0));
                    ui.horizontal(|ui| {
                        let ok = path.trim().ends_with(".wallet");
                        if ui.add_enabled(ok, primary_button("Import")).clicked() {
                            send(cmd_tx, WalletCommand::ImportFile(expand_home(path.trim())));
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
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
                    ui.label("The mnemonic (12 or 24 words):");
                    secret_field(
                        ui,
                        TextEdit::multiline(&mut mnemonic.0)
                            .password(true)
                            .desired_rows(2)
                            .desired_width(420.0),
                    );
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
                    password_field(ui, password, "wallet password");
                    ui.horizontal(|ui| {
                        let n = accounts
                            .trim()
                            .parse::<u32>()
                            .ok()
                            .filter(|n| (1..=100).contains(n));
                        if ui
                            .add_enabled(
                                valid.is_ok() && n.is_some() && !password.is_empty(),
                                primary_button("Add key"),
                            )
                            .clicked()
                        {
                            send(
                                cmd_tx,
                                WalletCommand::AddKey {
                                    file: file.clone(),
                                    wallet_secret: password.take(),
                                    mnemonic: mnemonic.take(),
                                    passphrase: use_passphrase.then(|| passphrase.take()),
                                    name: None,
                                    accounts: n.unwrap_or(1),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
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
                        ui.add(
                            TextEdit::singleline(name)
                                .hint_text("optional")
                                .desired_width(200.0),
                        );
                    });
                    ui.label(
                        RichText::new(format!("Account {index} (m/44'/111111'/{index}')")).weak(),
                    );
                    password_field(ui, password, "wallet password");
                    if *needs_passphrase {
                        password_field(ui, passphrase, "BIP39 passphrase");
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!password.is_empty(), primary_button("Create"))
                            .clicked()
                        {
                            send(
                                cmd_tx,
                                WalletCommand::CreateAccount {
                                    file: file.clone(),
                                    wallet_secret: password.take(),
                                    key_id: key_id.clone(),
                                    passphrase: needs_passphrase.then(|| passphrase.take()),
                                    name: Some(name.trim().to_string()).filter(|n| !n.is_empty()),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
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
                    password_field(ui, password, "wallet password");
                    if *needs_passphrase {
                        password_field(ui, passphrase, "BIP39 passphrase");
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!password.is_empty(), primary_button("Search"))
                            .clicked()
                        {
                            send(
                                cmd_tx,
                                WalletCommand::FindAccounts {
                                    file: file.clone(),
                                    wallet_secret: password.take(),
                                    key_id: key_id.clone(),
                                    passphrase: needs_passphrase.then(|| passphrase.take()),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }) && keep;
            }
            Dialog::ImportXpub {
                name,
                xpub,
                password,
            } => {
                keep = modal_window(ctx, window("Watch-only account"), close, |ui| {
                    ui.label("An account-level extended public key (kpub/xpub, m/44'/111111'/n'):");
                    ui.add(
                        TextEdit::multiline(xpub)
                            .desired_rows(2)
                            .desired_width(420.0),
                    );
                    ui.horizontal(|ui| {
                        ui.label("Name");
                        ui.add(
                            TextEdit::singleline(name)
                                .hint_text("optional")
                                .desired_width(200.0),
                        );
                    });
                    password_field(ui, password, "wallet password");
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !xpub.trim().is_empty() && !password.is_empty(),
                                primary_button("Add"),
                            )
                            .clicked()
                        {
                            send(
                                cmd_tx,
                                WalletCommand::ImportXpub {
                                    file: file.clone(),
                                    wallet_secret: password.take(),
                                    name: Some(name.trim().to_string()).filter(|n| !n.is_empty()),
                                    xpub: xpub.trim().to_string(),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }) && keep;
            }
            Dialog::RenameAccount {
                account,
                name,
                password,
            } => {
                keep = modal_window(ctx, window("Rename account"), close, |ui| {
                    ui.add(TextEdit::singleline(name).desired_width(260.0));
                    password_field(ui, password, "wallet password");
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!password.is_empty(), primary_button("Rename"))
                            .clicked()
                        {
                            send(
                                cmd_tx,
                                WalletCommand::RenameAccount {
                                    file: file.clone(),
                                    account: account.clone(),
                                    name: Some(name.trim().to_string()),
                                    secret: password.take(),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }) && keep;
            }
            Dialog::RenameWallet { title, password } => {
                keep = modal_window(ctx, window("Rename wallet"), close, |ui| {
                    ui.add(TextEdit::singleline(title).desired_width(260.0));
                    password_field(ui, password, "wallet password");
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !title.trim().is_empty() && !password.is_empty(),
                                primary_button("Rename"),
                            )
                            .clicked()
                        {
                            send(
                                cmd_tx,
                                WalletCommand::Rename {
                                    file: file.clone(),
                                    title: title.trim().to_string(),
                                    secret: password.take(),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }) && keep;
            }
            Dialog::ChangePassword { old, new, again } => {
                keep = modal_window(ctx, window("Change password"), close, |ui| {
                    password_field(ui, old, "current password");
                    password_field(ui, new, "new password");
                    password_field(ui, again, "new password again");
                    let weak = password_problem(&new.0);
                    let differ = !again.is_empty() && new.0 != again.0;
                    if let Some(p) = weak.as_deref().filter(|_| !new.is_empty()) {
                        ui.label(RichText::new(p).color(theme::ERROR));
                    } else if differ {
                        ui.label(RichText::new("The new passwords differ").color(theme::ERROR));
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !old.is_empty() && weak.is_none() && new.0 == again.0,
                                primary_button("Change"),
                            )
                            .clicked()
                        {
                            send(
                                cmd_tx,
                                WalletCommand::ChangeSecret {
                                    file: file.clone(),
                                    old: old.take(),
                                    new: new.take(),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }) && keep;
            }
            Dialog::Delete { file: f } => {
                keep = modal_window(ctx, window("Delete wallet"), close, |ui| {
                    ui.label(format!("Move `{f}` to the wallets folder's trash?"));
                    ui.label(RichText::new("Without its mnemonic, funds on its keys can't be recovered once the file is gone.").color(theme::WARN));
                    ui.horizontal(|ui| {
                        if ui.add(danger_button("Move to trash")).clicked() {
                            send(cmd_tx, WalletCommand::Delete(f.clone()));
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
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
                    r.request_focus();
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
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
                    ui.add(
                        TextEdit::singleline(path)
                            .hint_text("~/labels.jsonl")
                            .desired_width(420.0),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!path.trim().is_empty(), primary_button("Import"))
                            .clicked()
                        {
                            send(
                                cmd_tx,
                                WalletCommand::ImportLabels {
                                    file: file.clone(),
                                    path: expand_home(path.trim()),
                                },
                            );
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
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
                                            ui.label(format!("{} KAS", kas(*v)));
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
                        if *needs_passphrase {
                            password_field(ui, passphrase, "BIP39 passphrase");
                        }
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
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
                        if *needs_passphrase {
                            password_field(ui, passphrase, "BIP39 passphrase");
                        }
                        enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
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
            } => {
                let file = file.clone();
                let preview = Some((**preview).clone());
                // The account the draft spends from, whatever the sidebar shows now.
                let account = app
                    .wallets
                    .open
                    .get(&file)
                    .and_then(|w| w.account(&draft.account))
                    .map(|a| a.display_name())
                    .unwrap_or_else(|| "(account not open)".into());
                keep = modal_window(ctx, window("Confirm send"), close, |ui| {
                    kv_grid(ui, "wallet_confirm", |ui| {
                        kv(ui, "From", format!("{account} ({file})"));
                        // The outputs as generated: what gets signed.
                        let max = matches!(draft.target, SendTarget::Max(_));
                        // No label chips here: whose address it is comes from the
                        // wallet's derived addresses, never from a label file.
                        for (a, v) in preview.iter().flat_map(|p| &p.payments) {
                            kv_with(ui, "To", |ui| {
                                address_bare(ui, a);
                                ui.label(format!(
                                    "{} KAS{}",
                                    kas(*v),
                                    if max { " (max)" } else { "" }
                                ));
                                let own =
                                    preview.iter().flat_map(|p| &p.warnings).find_map(
                                        |w| match w {
                                            SendWarning::OwnAddress {
                                                address, account, ..
                                            } if address == a => Some(account.as_str()),
                                            _ => None,
                                        },
                                    );
                                match own {
                                    Some(acc) => ui.label(
                                        RichText::new(format!("this wallet: {acc}"))
                                            .color(theme::OK),
                                    ),
                                    None => ui.label(
                                        RichText::new("not this wallet's").color(theme::WARN),
                                    ),
                                };
                            });
                        }
                        if matches!(draft.target, SendTarget::Consolidate) {
                            kv(ui, "To", "this account's change address");
                        }
                        if let Some(p) = &preview {
                            kv(ui, "Fees", kas_usd(app, p.fees));
                            kv(ui, "Total", kas_usd(app, p.amount.saturating_add(p.fees)));
                            kv(ui, "Transactions", p.transactions.to_string());
                        }
                        kv(
                            ui,
                            "Inputs",
                            match &draft.coins {
                                CoinControl::Auto => "automatic".to_string(),
                                CoinControl::Exactly(s) => format!("exactly {} selected", s.len()),
                                CoinControl::Prefer(s) => format!("{} selected first", s.len()),
                            },
                        );
                    });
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
                            privacy_lines(ui, r);
                        }
                    }
                    ui.add_space(6.0);
                    let r = password_field(ui, password, "wallet password");
                    if *needs_passphrase {
                        password_field(ui, passphrase, "BIP39 passphrase");
                    }
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.horizontal(|ui| {
                        let ok = !password.is_empty() && preview.is_some();
                        if (ui
                            .add_enabled(ok, primary_button("Sign and send"))
                            .clicked()
                            || (enter && ok))
                            && ok
                        {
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
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }) && keep;
            }
        }
        if keep {
            self.dialog = Some(dialog);
        } else {
            self.dialog_scope = None;
        }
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
                for (pos, typed) in &mut b.verify {
                    ui.horizontal(|ui| {
                        ui.label(format!("Word {}", *pos + 1));
                        ui.add(TextEdit::singleline(typed).desired_width(140.0));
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

    /// The create wizard: name, mnemonic (new and shown once, or imported), checking the
    /// backup, then the password. Returns false once done or cancelled.
    fn create_wizard(
        &mut self,
        ui: &mut Ui,
        app: &mut App,
        cmd_tx: &CommandSender,
        w: &mut CreateWizard,
    ) -> bool {
        let mut keep = true;
        match w.step {
            CreateStep::Name => {
                ui.horizontal(|ui| {
                    ui.label("Title");
                    ui.add(TextEdit::singleline(&mut w.title).desired_width(260.0));
                });
                ui.radio_value(&mut w.import, false, "A new mnemonic");
                ui.radio_value(&mut w.import, true, "Import an existing mnemonic");
                if !w.import {
                    ui.horizontal(|ui| {
                        ui.label("Words");
                        ui.radio_value(&mut w.words, 12, "12");
                        ui.radio_value(&mut w.words, 24, "24");
                    });
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!w.title.trim().is_empty(), primary_button("Next"))
                        .clicked()
                    {
                        if !w.import {
                            send(
                                cmd_tx,
                                WalletCommand::GenerateMnemonic {
                                    request: w.request,
                                    words: w.words,
                                },
                            );
                        }
                        w.step = CreateStep::Mnemonic;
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
                        placeholder(ui, "Making a mnemonic…");
                    } else {
                        ui.label(RichText::new(
                            "Write these words down, in order, and keep them offline. They are the only \
                             way to recover the funds, and anyone who has them controls them.",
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
                    ui.label("The mnemonic (12 or 24 words):");
                    secret_field(
                        ui,
                        TextEdit::multiline(&mut w.mnemonic.0)
                            .password(true)
                            .desired_rows(2)
                            .desired_width(420.0),
                    );
                    if !w.mnemonic.is_empty()
                        && let Err(e) = x4kas_core::wallet::validate_mnemonic(&w.mnemonic.0)
                    {
                        ui.label(RichText::new(format!("{e:#}")).color(theme::ERROR));
                    }
                }
                ui.checkbox(&mut w.use_passphrase, "Add a BIP39 passphrase (the “25th word”)")
                    .on_hover_text("Asked for at every send; without it the mnemonic alone recovers different accounts");
                if w.use_passphrase {
                    password_field(ui, &mut w.passphrase, "BIP39 passphrase");
                    if !w.import {
                        password_field(ui, &mut w.passphrase_again, "again");
                    }
                }
                let valid = x4kas_core::wallet::validate_mnemonic(&w.mnemonic.0).is_ok();
                let pass_ok = !w.use_passphrase
                    || (!w.passphrase.is_empty()
                        && (w.import || w.passphrase.0 == w.passphrase_again.0));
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
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }
            CreateStep::Verify => {
                ui.label("Check the backup: type these words of the mnemonic.");
                let words: Vec<&str> = w.mnemonic.0.split_whitespace().collect();
                let mut all_ok = true;
                for (pos, typed) in &mut w.verify {
                    ui.horizontal(|ui| {
                        ui.label(format!("Word {}", *pos + 1));
                        ui.add(TextEdit::singleline(typed).desired_width(140.0));
                    });
                    all_ok &= words
                        .get(*pos)
                        .is_some_and(|wd| wd.eq_ignore_ascii_case(typed.trim()));
                }
                ui.horizontal(|ui| {
                    if ui.add_enabled(all_ok, primary_button("Next")).clicked() {
                        w.skipped_verify = false;
                        w.step = CreateStep::Secure;
                    }
                    if ui.button("Back").clicked() {
                        w.step = CreateStep::Mnemonic;
                    }
                    if ui
                        .button("Back up later")
                        .on_hover_text(
                            "Create the wallet now; it is marked not backed up until you show \
                             its words again and confirm them",
                        )
                        .clicked()
                    {
                        w.skipped_verify = true;
                        w.step = CreateStep::Secure;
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
                    "A password to encrypt the wallet file (asked to open it and at every send):",
                );
                password_field(ui, &mut w.password, "password");
                password_field(ui, &mut w.password_again, "again");
                let weak = password_problem(&w.password.0);
                if let Some(p) = weak.as_deref().filter(|_| !w.password.is_empty()) {
                    ui.label(RichText::new(p).color(theme::ERROR));
                } else if !w.password_again.is_empty() && w.password.0 != w.password_again.0 {
                    ui.label(RichText::new("The passwords differ").color(theme::ERROR));
                }
                ui.horizontal(|ui| {
                    ui.label("HD accounts to create");
                    ui.add(TextEdit::singleline(&mut w.accounts).desired_width(40.0));
                    if w.import {
                        let connected =
                            !matches!(app.connection, x4kas_core::app::ActiveConnection::None);
                        if ui
                            .add_enabled(
                                connected && w.discovery_request.is_none(),
                                Button::new("Find used accounts"),
                            )
                            .on_hover_text(
                                "Ask the node which of the first BIP44 accounts hold funds",
                            )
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
                let n = w
                    .accounts
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=100).contains(n));
                ui.horizontal(|ui| {
                    let ok = password_problem(&w.password.0).is_none()
                        && w.password.0 == w.password_again.0
                        && n.is_some();
                    if ui
                        .add_enabled(ok, primary_button("Create wallet"))
                        .clicked()
                    {
                        send(
                            cmd_tx,
                            WalletCommand::Create(CreateWallet {
                                title: w.title.trim().to_string(),
                                wallet_secret: w.password.take(),
                                mnemonic: w.mnemonic.take(),
                                passphrase: w.use_passphrase.then(|| w.passphrase.take()),
                                accounts: n.unwrap_or(1),
                                backed_up: w.import || !w.skipped_verify,
                            }),
                        );
                        keep = false;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }
        }
        keep
    }
}

/// What the send form's amounts are in: KAS, or USD at the market price if known.
fn amount_unit(app: &App, usd: bool) -> AmountUnit {
    if usd {
        AmountUnit::Usd(app.market_data.as_ref().map(|m| m.price_usd))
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
    a: &'a AccountView,
    filter: &str,
    state: Option<UtxoState>,
    sort: UtxoSort,
) -> Vec<&'a UtxoRow> {
    let needle = filter.trim().to_lowercase();
    let mut rows: Vec<&UtxoRow> = a
        .utxos
        .iter()
        .filter(|u| state.is_none_or(|s| u.state == s))
        .filter(|u| {
            needle.is_empty()
                || u.address.to_lowercase().contains(&needle)
                || u.outpoint.to_string().contains(&needle)
                || u.label
                    .as_ref()
                    .is_some_and(|l| l.to_lowercase().contains(&needle))
        })
        .collect();
    match sort {
        UtxoSort::Newest => rows.sort_by_key(|x| std::cmp::Reverse(x.block_daa_score)),
        UtxoSort::Oldest => rows.sort_by_key(|x| x.block_daa_score),
        UtxoSort::Largest => rows.sort_by_key(|x| std::cmp::Reverse(x.amount)),
        UtxoSort::Smallest => rows.sort_by_key(|x| x.amount),
    }
    rows
}

/// A UTXO's age from its confirmations (DAA score steps, ten a second).
fn age_text(confirmations: u64) -> String {
    let secs = confirmations / 10;
    if secs < 60 {
        format!("{secs}s")
    } else {
        x4kas_core::format::format_duration(std::time::Duration::from_secs(secs / 60 * 60))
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

/// What `sompi` is worth in USD at the market price, while there is one.
fn usd(app: &App, sompi: u64) -> Option<String> {
    app.market_data
        .as_ref()
        .filter(|m| m.price_usd > 0.0)
        .map(|m| format_usd_exact(sompi_to_usd(sompi, m.price_usd)))
}

/// KAS with its USD value when known: `12.5 KAS | $1.84`.
fn kas_usd(app: &App, sompi: u64) -> String {
    match usd(app, sompi) {
        Some(u) => format!("{} KAS | {u}", kas(sompi)),
        None => format!("{} KAS", kas(sompi)),
    }
}

fn privacy_lines(ui: &mut Ui, report: &PrivacyReport) {
    for (warn, line) in report.lines() {
        let color = if warn { theme::WARN } else { theme::TEXT_DIM };
        ui.label(RichText::new(format!("{} {line}", if warn { "⚠" } else { "•" })).color(color));
    }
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
        ui.label(RichText::new(format!("⚠ {}", w.text())).color(theme::WARN));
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

fn sync_chip(sync: &SyncView) -> (String, egui::Color32) {
    match sync {
        SyncView::Synced => ("● synced".into(), theme::OK),
        SyncView::NodeSyncing => ("◐ node syncing".into(), theme::WARN),
        SyncView::Connecting => ("◌ connecting".into(), theme::WARN),
        SyncView::Offline => ("○ offline".into(), theme::TEXT_DIM),
        SyncView::NoUtxoIndex => ("⚠ the node has no UTXO index".into(), theme::ERROR),
        SyncView::Error(e) => (format!("⚠ {e}"), theme::ERROR),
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
