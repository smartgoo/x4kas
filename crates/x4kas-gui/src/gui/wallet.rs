//! Wallet tab: HD wallets on rusty-kaspa's wallet SDK. A sidebar lists the wallet files
//! (several may be open at once) with each open wallet's keys and accounts; the account
//! on show has an Overview (balances, receive address, xpub, rescan), its derived
//! Addresses (receive and change chains with their paths), its UTXOs (select, freeze,
//! spend), Send (outputs, fee level, coin control, a live preview, a confirmation with
//! the password) and its History. The Receive card makes a payment link with its QR code;
//! keys are backed up (the words shown again, three asked back) from the sidebar; open
//! wallets lock themselves after a time without input or a sleep (`auto_lock`). Every
//! request goes to the controller as a `UiCommand::Wallet`; passwords and mnemonics live
//! only in this tab's dialogs and are zeroized when a dialog closes.

use std::collections::{BTreeMap, BTreeSet};

use eframe::egui::{self, Button, RichText, TextEdit, Ui};
use egui_extras::Column;

use super::theme;
use super::widgets::{
    CARD_GAP, address, card, card_overhead, card_with_header, copy_value_of, danger_button, kv,
    kv_grid, kv_with, modal_window, page_table, placeholder, primary_button, table_header,
    table_row_height, transaction_id, weighted_columns,
};
use x4kas_core::app::{ActiveConnection, App};
use x4kas_core::controller::{CommandSender, UiCommand};
use x4kas_core::format::{format_sompi_exact, format_utc, parse_kas_to_sompi, shorten_middle};
use x4kas_core::wallet::{
    AccountView, AutoLock, Chain, CoinControl, CreateWallet, GAP_LIMIT, KeyView, Outpoint,
    PaymentUri, QrMatrix, Secret, SendDraft, SendPreview, SendStatus, SendTarget, SendWarning,
    SyncView, UtxoState, WalletCommand, WalletNotice, WalletsState, address_groups, zeroize_string,
};
use x4kas_core::watch::validate_address;

const SIDEBAR_WIDTH: f32 = 300.0;
/// Why the public resolver is a privacy risk for a wallet.
const RESOLVER_PRIVACY: &str = "Connected through the public resolver: a public node someone else \
     runs sees every address of your open wallets and can link them to each other and to your IP \
     address. Connect to your own node (started with --utxoindex) for privacy.";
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
    ui.add(
        TextEdit::singleline(&mut pw.0)
            .password(true)
            .hint_text(hint)
            .desired_width(260.0),
    )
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
}

impl View {
    const ALL: [View; 5] = [
        View::Overview,
        View::Addresses,
        View::Utxos,
        View::Send,
        View::History,
    ];
    fn label(self) -> &'static str {
        match self {
            View::Overview => "Overview",
            View::Addresses => "Addresses",
            View::Utxos => "UTXOs",
            View::Send => "Send",
            View::History => "History",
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
        index: String,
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
    /// Show a key's recovery secret (after its password), then ask words back.
    Backup(Box<BackupDialog>),
    /// The draft and the preview reviewed: what is signed is what was shown.
    ConfirmSend {
        draft: SendDraft,
        preview: SendPreview,
        password: Pw,
        passphrase: Pw,
        needs_passphrase: bool,
    },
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
    lock_clock: Option<(AutoLock, std::time::Instant)>,
    /// Wallets auto-lock closed, hidden until they report closed.
    locking: BTreeSet<String>,
    /// The receive card's payment request: an amount (KAS) and a message.
    request_amount: String,
    request_message: String,
    /// The QR code on show, by the text it encodes.
    qr: Option<(String, Result<QrMatrix, String>)>,
    /// The public resolver's privacy note was dismissed (for this run).
    privacy_dismissed: bool,
}

fn send(cmd_tx: &CommandSender, cmd: WalletCommand) {
    let _ = cmd_tx.send(UiCommand::Wallet(cmd));
}

impl WalletTab {
    pub fn modal_open(&self) -> bool {
        self.dialog.is_some()
    }

    fn next_request(&mut self) -> u64 {
        self.request_seq += 1;
        self.request_seq
    }

    /// Lock (close) the open wallets after the idle period Settings sets, or when the
    /// machine wakes from sleep. Called every frame, whatever the tab.
    pub fn auto_lock(&mut self, ctx: &egui::Context, app: &mut App, cmd_tx: &CommandSender) {
        let wall = x4kas_core::format::now_ms();
        let (clock, base) = self.lock_clock.get_or_insert_with(|| {
            (
                AutoLock::new(wall, std::time::Duration::ZERO),
                std::time::Instant::now(),
            )
        });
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
        self.locking.retain(|f| app.wallets.open.contains_key(f));
        let Some(reason) = clock.tick(wall, base.elapsed(), input, &app.wallets.settings) else {
            return;
        };
        let open: Vec<String> = app
            .wallets
            .open
            .keys()
            .filter(|f| !self.locking.contains(*f))
            .cloned()
            .collect();
        if open.is_empty() {
            return;
        }
        for f in &open {
            send(cmd_tx, WalletCommand::Close(f.clone()));
        }
        self.locking.extend(open);
        // Typed passwords and shown phrases go with the wallets.
        self.dialog = None;
        app.wallets.revealed = None;
        app.wallets.generated_mnemonic = None;
        tracing::info!("{}", reason.text());
        app.wallets.push_notice(WalletNotice {
            seq: 0,
            wallet: String::new(),
            account: None,
            text: reason.text(),
            txid: None,
        });
        app.mark_dirty();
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
                    let icon = if open { "🔓" } else { "🔒" };
                    let text = RichText::new(format!("{icon} {}", f.display_name()));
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
                            "A BIP32 key (mnemonic){}\n{}\nId: {}\nRight-click to show its recovery phrase",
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
                        .on_hover_text(
                            "A new HD account on this key (next BIP44 index, or one you pick)",
                        )
                        .clicked()
                    {
                        self.dialog = Some(Dialog::NewAccount {
                            key_id: key.id.clone(),
                            needs_passphrase: key.has_passphrase,
                            name: String::new(),
                            index: String::new(),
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
        self.status_lines(ui, &mut app.wallets);
        self.privacy_note(ui, app);
        let Some(file) = app
            .wallets
            .selected
            .clone()
            .filter(|f| self.is_shown(app, f))
        else {
            card(ui, "Wallet", |ui| {
                placeholder(ui, "Open a wallet in the list, or create one.");
                ui.label(RichText::new(
                    "Wallets are HD (BIP32/BIP44) wallets of rusty-kaspa's wallet SDK, kept encrypted \
                     under ~/.x4kas/wallets/. Several can be open at once; each follows the node x4kas is \
                     connected to.",
                ).weak());
            });
            return;
        };
        let wallet = app.wallets.open[&file].clone();
        // Header: the wallet, its sync state and actions.
        card_with_header(
            ui,
            wallet.file.display_name(),
            self,
            |ui, this| {
                let (text, color) = sync_chip(&wallet.sync);
                ui.label(RichText::new(text).color(color));
                ui.label(RichText::new(format!("| {}", wallet.network)).weak());
                if app.connection == ActiveConnection::Resolver {
                    ui.label(RichText::new("| public node ⚠").color(theme::WARN))
                        .on_hover_text(RESOLVER_PRIVACY);
                }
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
                    if ui.button("Close (lock)").clicked() {
                        send(cmd_tx, WalletCommand::Close(file.clone()));
                        ui.close();
                    }
                });
            },
            |ui, this| {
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
                        ui.label(format!("{} KAS", kas(t.mature)));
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
            View::Utxos => self.utxos(ui, cmd_tx, &file, &account, table_height),
            View::Send => self.send_view(ui, app, cmd_tx, &file, &account),
            View::History => self.history(ui, app, cmd_tx, &file, &account, table_height),
        }
    }

    /// While wallets are open on the public resolver: it hands their addresses to a
    /// node run by someone else.
    fn privacy_note(&mut self, ui: &mut Ui, app: &App) {
        if self.privacy_dismissed
            || app.connection != ActiveConnection::Resolver
            || !app.wallets.open.keys().any(|f| self.is_shown(app, f))
        {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("⚠ {RESOLVER_PRIVACY}")).color(theme::WARN));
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

    fn status_lines(&mut self, ui: &mut Ui, w: &mut WalletsState) {
        let mut clear_error = false;
        let mut clear_notice = false;
        if let Some(e) = &w.error {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("⚠ {e}")).color(theme::ERROR));
                clear_error = ui.small_button("×").clicked();
            });
        } else if let Some(n) = &w.notice {
            ui.horizontal(|ui| {
                ui.label(RichText::new(n).color(theme::OK));
                clear_notice = ui.small_button("×").clicked();
            });
        }
        if clear_error {
            w.error = None;
        }
        if clear_notice {
            w.notice = None;
        }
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
                        b.map(|b| format!("{} KAS", kas(b.mature)))
                            .unwrap_or("—".into()),
                    );
                    kv(
                        ui,
                        "Pending",
                        b.map(|b| format!("{} KAS", kas(b.pending)))
                            .unwrap_or("—".into()),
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
                match &a.receive_address {
                    Some(r) => {
                        address(ui, r);
                        let index = a
                            .addresses
                            .iter()
                            .filter(|x| x.chain == Chain::Receive)
                            .map(|x| x.index)
                            .max();
                        if let Some(i) = index {
                            ui.label(
                                RichText::new(format!("receive address {i} of the account")).weak(),
                            );
                        }
                        self.payment_request(ui, r);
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
                    kv(
                        ui,
                        "Path",
                        format!(
                            "m/44'/111111'/{i}'  (hardened to the account; chain and index are not, so the xpub can follow it)"
                        ),
                    );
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
                if let Some(c) = &a.change_address {
                    kv_with(ui, "Change address", |ui| address(ui, c));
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
        ui.horizontal_top(|ui| {
            match self.qr.as_ref().map(|(_, q)| q) {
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
                if uri != address {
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
            |ui, _| {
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
                    .column(Column::auto().at_least(40.0));
                table_header(
                    table,
                    &[
                        "Chain", "Index", "Path", "Address", "Balance", "UTXOs", "Used",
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
                        row.col(|ui| address(ui, &r.address));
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
                    });
                });
            },
        );
    }

    fn utxos(
        &mut self,
        ui: &mut Ui,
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
            let row_height = table_row_height(ui);
            let table = page_table(ui, height)
                .column(Column::auto().at_least(24.0))
                .column(Column::auto().at_least(220.0))
                .column(Column::remainder().at_least(200.0))
                .column(Column::auto().at_least(80.0))
                .column(Column::auto().at_least(100.0))
                .column(Column::auto().at_least(90.0))
                .column(Column::auto().at_least(80.0));
            let selection = self.selection.entry(key.clone()).or_default();
            table_header(
                table,
                &[
                    "",
                    "Outpoint",
                    "Address",
                    "Chain",
                    "Amount",
                    "DAA score",
                    "State",
                ],
            )
            .body(|body| {
                body.rows(row_height, a.utxos.len(), |mut row| {
                    let u = &a.utxos[row.index()];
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
                        ui.label(RichText::new(u.block_daa_score.to_string()).weak());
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
                });
            });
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
                    RichText::new("A watch-only account can't sign: it has no key in this wallet.")
                        .color(theme::WARN),
                );
                return;
            }
            ui.checkbox(
                &mut self.send.consolidate,
                "Consolidate: send everything selected back to this account",
            )
            .on_hover_text("Compound UTXOs into one on the account's change address");
            if !self.send.consolidate {
                let multiple = self.send.outputs.len() > 1;
                let mut remove = None;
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
                                .hint_text("KAS")
                                .desired_width(120.0),
                        );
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
                    // amount.
                    if to.contains('?') {
                        match PaymentUri::parse(to) {
                            Ok(uri) => {
                                *to = uri.address;
                                if let Some(v) = uri.amount {
                                    *amount = kas(v);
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
                ui.horizontal(|ui| {
                    if ui.small_button("+ Output").clicked() {
                        self.send.outputs.push((String::new(), String::new()));
                        self.send.max = false;
                    }
                    ui.add_enabled_ui(self.send.outputs.len() == 1, |ui| {
                        ui.checkbox(&mut self.send.max, "Max")
                            .on_hover_text("Everything the inputs hold, minus the fees");
                    });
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
            match &status {
                SendStatus::Estimated(p) if fresh => {
                    kv_grid(ui, "wallet_preview", |ui| {
                        kv(ui, "Amount", format!("{} KAS", kas(p.amount)));
                        kv(ui, "Fees", format!("{} KAS", kas(p.fees)));
                        kv(ui, "Total", format!("{} KAS", kas(p.amount + p.fees)));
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
                    if ui.add(primary_button("Review and send…")).clicked() {
                        review = Some(p.clone());
                    }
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
                _ if draft.is_none() => placeholder(ui, "Fill in a destination and an amount"),
                _ => placeholder(ui, "Estimating…"),
            }
        });
        if let Some(preview) = review
            && let Some(d) = draft
        {
            let needs_passphrase = a
                .key_id
                .as_ref()
                .and_then(|k| {
                    app.wallets
                        .open
                        .get(file)
                        .and_then(|w| w.keys.iter().find(|x| &x.id == k))
                })
                .is_some_and(|k| k.has_passphrase);
            self.dialog = Some(Dialog::ConfirmSend {
                draft: d,
                preview,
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
                    Ok(r) if r >= 1.0 => Some(r),
                    _ => {
                        errors.push("The custom fee rate must be a number of at least 1".into());
                        return None;
                    }
                },
            },
            FeeChoice::Low => app.wallets.fee_rates.map(|r| r.low),
            FeeChoice::Normal => app.wallets.fee_rates.map(|r| r.normal),
            FeeChoice::Priority => app.wallets.fee_rates.map(|r| r.priority),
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
            for (i, (to, amount)) in f.outputs.iter().enumerate() {
                if to.trim().is_empty() || amount.trim().is_empty() {
                    return None;
                }
                match parse_kas_to_sompi(amount) {
                    Some(v) if v > 0 => outputs.push((to.trim().to_string(), v as u64)),
                    _ => {
                        errors.push(format!(
                            "output {}: `{}` isn't a positive KAS amount",
                            i + 1,
                            amount.trim()
                        ));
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
        card_with_header(
            ui,
            "History",
            &mut (),
            |ui, _| {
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
            |ui, _| {
                if let Some(e) = &page.error {
                    ui.label(RichText::new(e).color(theme::ERROR));
                }
                let row_height = table_row_height(ui);
                let table = page_table(ui, height)
                    .column(Column::auto().at_least(150.0))
                    .column(Column::auto().at_least(80.0))
                    .column(Column::auto().at_least(110.0))
                    .column(Column::auto().at_least(90.0))
                    .column(Column::remainder().at_least(200.0));
                table_header(table, &["Time", "Kind", "Amount", "Fees", "Transaction"]).body(
                    |body| {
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
                                ui.label(
                                    RichText::new(format!("{sign}{}", kas(r.value))).color(color),
                                );
                            });
                            row.col(|ui| {
                                ui.label(r.fees.map(kas).unwrap_or_else(|| "—".into()));
                            });
                            row.col(|ui| transaction_id(ui, &r.txid));
                        });
                    },
                );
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

    // --- Dialogs ---

    fn dialogs(&mut self, ctx: &egui::Context, app: &mut App, cmd_tx: &CommandSender, close: bool) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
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
                    ui.add(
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
                    ui.horizontal(|ui| {
                        ui.label("BIP44 index");
                        ui.add(
                            TextEdit::singleline(index)
                                .hint_text("next free")
                                .desired_width(80.0),
                        );
                        let shown = index
                            .trim()
                            .parse::<u64>()
                            .map(|i| i.to_string())
                            .unwrap_or_else(|_| "n".into());
                        ui.label(RichText::new(format!("m/44'/111111'/{shown}'")).weak());
                    });
                    let index_ok = index.trim().is_empty()
                        || index.trim().parse::<u64>().is_ok_and(|i| i < (1 << 31));
                    if !index_ok {
                        ui.label(
                            RichText::new("The index must be below 2^31 (it is hardened)")
                                .color(theme::ERROR),
                        );
                    }
                    password_field(ui, password, "wallet password");
                    if *needs_passphrase {
                        password_field(ui, passphrase, "BIP39 passphrase");
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(index_ok && !password.is_empty(), primary_button("Create"))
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
                                    index: index.trim().parse().ok(),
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
                    let differ = !again.is_empty() && new.0 != again.0;
                    if differ {
                        ui.label(RichText::new("The new passwords differ").color(theme::ERROR));
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !old.is_empty() && !new.is_empty() && new.0 == again.0,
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
            Dialog::Backup(b) => {
                let title = format!("Back up {}", b.key_name);
                keep = modal_window(ctx, window(&title), close, |ui| {
                    keep = self.backup(ui, app, cmd_tx, &file, b);
                }) && keep;
                if !keep {
                    app.wallets.revealed = None;
                }
            }
            Dialog::ConfirmSend {
                draft,
                preview,
                password,
                passphrase,
                needs_passphrase,
            } => {
                let preview = Some(preview.clone());
                let account = app
                    .wallets
                    .selected_account_of(&file)
                    .map(|a| a.display_name())
                    .unwrap_or_default();
                keep = modal_window(ctx, window("Confirm send"), close, |ui| {
                    kv_grid(ui, "wallet_confirm", |ui| {
                        kv(ui, "From", format!("{account} ({file})"));
                        match &draft.target {
                            SendTarget::Outputs(o) => {
                                for (a, v) in o {
                                    kv_with(ui, "To", |ui| {
                                        address(ui, a);
                                        ui.label(format!("{} KAS", kas(*v)));
                                    });
                                }
                            }
                            SendTarget::Max(a) => kv_with(ui, "To", |ui| {
                                address(ui, a);
                                ui.label(format!(
                                    "{} KAS (max)",
                                    preview
                                        .as_ref()
                                        .map(|p| kas(p.amount))
                                        .unwrap_or("—".into())
                                ));
                            }),
                            SendTarget::Consolidate => {
                                kv(ui, "To", "this account's change address")
                            }
                        }
                        if let Some(p) = &preview {
                            kv(ui, "Fees", format!("{} KAS", kas(p.fees)));
                            kv(ui, "Total", format!("{} KAS", kas(p.amount + p.fees)));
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
                    let destinations: Vec<&String> = match &draft.target {
                        SendTarget::Outputs(o) => o.iter().map(|(a, _)| a).collect(),
                        SendTarget::Max(a) => vec![a],
                        SendTarget::Consolidate => Vec::new(),
                    };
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
            } else if let Some(e) = app.wallets.error.take() {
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
                        app.wallets.error = None;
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
                            b.verify = pick_positions(n, self.request_seq)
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
                    ui.add(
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
                            w.verify = pick_positions(n, w.request)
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
                if !w.password_again.is_empty() && w.password.0 != w.password_again.0 {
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
                            _ => {}
                        },
                        None => placeholder(ui, "Looking for accounts…"),
                    }
                }
                let n = w
                    .accounts
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=100).contains(n));
                ui.horizontal(|ui| {
                    let ok =
                        !w.password.is_empty() && w.password.0 == w.password_again.0 && n.is_some();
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

/// Three distinct word positions to ask back, varying per wizard.
fn pick_positions(n: usize, seed: u64) -> Vec<usize> {
    let mut out = Vec::new();
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407)
        ^ x4kas_core::format::now_ms();
    while out.len() < 3.min(n) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let p = (x % n as u64) as usize;
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out.sort();
    out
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

fn sync_chip(sync: &SyncView) -> (String, egui::Color32) {
    match sync {
        SyncView::Synced => ("● synced".into(), theme::OK),
        SyncView::NodeSyncing => ("◐ node syncing".into(), theme::WARN),
        SyncView::Connecting => ("◌ connecting".into(), theme::WARN),
        SyncView::Offline => ("○ offline: connect to a node".into(), theme::TEXT_DIM),
        SyncView::NoUtxoIndex => ("⚠ the node has no UTXO index".into(), theme::ERROR),
        SyncView::Error(e) => (format!("⚠ {e}"), theme::ERROR),
    }
}

/// What the send form holds, to tell an edit.
fn form_key(f: &SendForm) -> String {
    format!(
        "{:?}|{}|{}|{:?}|{}|{}|{}|{:?}",
        f.outputs, f.max, f.consolidate, f.fee, f.custom_rate, f.priority_fee, f.payload, f.coins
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
