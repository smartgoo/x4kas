//! The frontends' wallet requests (`UiCommand::Wallet`) and how the controller runs
//! them: each in a task of its own, the outcome written into `App.wallets`. Secrets
//! travel as the SDK's [`Secret`] (zeroized on drop) and never show in `Debug`.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::RwLock;

use super::meta::LabelKind;
use super::pskb::PskbSummary;
use super::service::{CreateWallet, SendDraft, SendResult, WalletRegistry, friendly_error};
use super::state::*;
use super::{Secret, generate_mnemonic};
use crate::app::App;
use crate::format::redact;

pub enum WalletCommand {
    /// List the wallet files again.
    RefreshFiles,
    /// Make a mnemonic for the create wizard (`App.wallets.generated_mnemonic`).
    GenerateMnemonic {
        request: u64,
        words: u8,
    },
    /// Look for a mnemonic's funded BIP44 accounts (`App.wallets.discovery`).
    Discover {
        request: u64,
        mnemonic: Secret,
        passphrase: Option<Secret>,
    },
    Create(CreateWallet),
    /// Copy a `.wallet` file (kaspa-ng, kaspa-cli) into the wallets folder.
    ImportFile(PathBuf),
    Open {
        file: String,
        secret: Secret,
    },
    Close(String),
    Rename {
        file: String,
        title: String,
        secret: Secret,
    },
    ChangeSecret {
        file: String,
        old: Secret,
        new: Secret,
    },
    /// Move a closed wallet's file to the trash folder beside it.
    Delete(String),
    AddKey {
        file: String,
        wallet_secret: Secret,
        mnemonic: Secret,
        passphrase: Option<Secret>,
        name: Option<String>,
        accounts: u32,
    },
    CreateAccount {
        file: String,
        wallet_secret: Secret,
        key_id: String,
        passphrase: Option<Secret>,
        name: Option<String>,
    },
    /// Look for a key's used accounts and create the ones the wallet lacks.
    FindAccounts {
        file: String,
        wallet_secret: Secret,
        key_id: String,
        passphrase: Option<Secret>,
    },
    ImportXpub {
        file: String,
        wallet_secret: Secret,
        name: Option<String>,
        xpub: String,
    },
    RenameAccount {
        file: String,
        account: String,
        name: Option<String>,
        secret: Secret,
    },
    NewAddress {
        file: String,
        account: String,
        chain: Chain,
    },
    Rescan {
        file: String,
        account: String,
        window: Option<usize>,
        depth: Option<u32>,
    },
    Freeze {
        file: String,
        account: String,
        outpoints: Vec<Outpoint>,
        frozen: bool,
    },
    /// Preview a draft (`App.wallets.send`); a later estimate makes an earlier one stale.
    Estimate {
        file: String,
        draft: SendDraft,
        generation: u64,
    },
    /// Sign and submit the send `preview` shows, as reviewed.
    Send {
        file: String,
        draft: SendDraft,
        preview: SendPreview,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    },
    History {
        file: String,
        account: String,
        start: u64,
        count: u64,
    },
    FeeRates,
    /// Decrypt a key's recovery secret for a backup (`App.wallets.revealed`).
    RevealSecret {
        request: u64,
        file: String,
        key_id: String,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    },
    /// The user confirmed writing a key's recovery secret down.
    MarkBackedUp {
        file: String,
        key_id: String,
    },
    /// Save the wallets' settings (auto-lock): the frontend sets `App.wallets.settings`
    /// first, and the save writes what it holds then.
    Settings(super::WalletSettings),
    /// Set (or with an empty label, remove) a wallet label.
    SetLabel {
        file: String,
        kind: LabelKind,
        key: String,
        label: String,
    },
    /// Apply a BIP329 label file.
    ImportLabels {
        file: String,
        path: PathBuf,
    },
    /// Write the wallet's labels as a BIP329 file under the exports folder.
    ExportLabels(String),
    /// Write an account's history as CSV under the exports folder.
    ExportHistory {
        file: String,
        account: String,
    },
    SignMessage {
        request: u64,
        file: String,
        account: String,
        address: String,
        message: String,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    },
    /// The unsigned PSKB of a reviewed send (`App.wallets.pskb`).
    PskbCreate {
        request: u64,
        file: String,
        draft: SendDraft,
        preview: SendPreview,
    },
    /// Read a PSKB to show what it does (for an account: which outputs are its own).
    PskbRead {
        request: u64,
        file: String,
        account: String,
        text: String,
    },
    /// Sign a PSKB whose summary (`reviewed`, from a `PskbRead` of the same text) the
    /// user confirmed.
    PskbSign {
        request: u64,
        file: String,
        account: String,
        text: String,
        reviewed: Box<PskbSummary>,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    },
    PskbBroadcast {
        request: u64,
        file: String,
        account: String,
        text: String,
        reviewed: Box<PskbSummary>,
    },
    /// Work out a replacement's fees (`secrets: None`), or sign and submit it.
    SpeedUp {
        file: String,
        account: String,
        txid: String,
        fee_rate: f64,
        secrets: Option<(Secret, Option<Secret>)>,
        /// The replacement the user was shown (fees and payments), when signing.
        expected: Option<SpeedUpQuote>,
    },
    /// A command sent by a dialog waiting for its answer: the notice reporting its
    /// outcome carries `request` (`WalletNotice::request`), so the dialog takes no
    /// other command's "done" or failure for its own.
    Tagged {
        request: u64,
        command: Box<WalletCommand>,
    },
}

impl WalletCommand {
    /// The command's name, for the log.
    pub fn kind(&self) -> &'static str {
        match self {
            WalletCommand::RefreshFiles => "RefreshFiles",
            WalletCommand::GenerateMnemonic { .. } => "GenerateMnemonic",
            WalletCommand::Discover { .. } => "Discover",
            WalletCommand::Create(_) => "Create",
            WalletCommand::ImportFile(_) => "ImportFile",
            WalletCommand::Open { .. } => "Open",
            WalletCommand::Close(_) => "Close",
            WalletCommand::Rename { .. } => "Rename",
            WalletCommand::ChangeSecret { .. } => "ChangeSecret",
            WalletCommand::Delete(_) => "Delete",
            WalletCommand::AddKey { .. } => "AddKey",
            WalletCommand::CreateAccount { .. } => "CreateAccount",
            WalletCommand::FindAccounts { .. } => "FindAccounts",
            WalletCommand::ImportXpub { .. } => "ImportXpub",
            WalletCommand::RenameAccount { .. } => "RenameAccount",
            WalletCommand::NewAddress { .. } => "NewAddress",
            WalletCommand::Rescan { .. } => "Rescan",
            WalletCommand::Freeze { .. } => "Freeze",
            WalletCommand::Estimate { .. } => "Estimate",
            WalletCommand::Send { .. } => "Send",
            WalletCommand::History { .. } => "History",
            WalletCommand::FeeRates => "FeeRates",
            WalletCommand::RevealSecret { .. } => "RevealSecret",
            WalletCommand::MarkBackedUp { .. } => "MarkBackedUp",
            WalletCommand::Settings(_) => "Settings",
            WalletCommand::SetLabel { .. } => "SetLabel",
            WalletCommand::ImportLabels { .. } => "ImportLabels",
            WalletCommand::ExportLabels(_) => "ExportLabels",
            WalletCommand::ExportHistory { .. } => "ExportHistory",
            WalletCommand::SignMessage { .. } => "SignMessage",
            WalletCommand::PskbCreate { .. } => "PskbCreate",
            WalletCommand::PskbRead { .. } => "PskbRead",
            WalletCommand::PskbSign { .. } => "PskbSign",
            WalletCommand::PskbBroadcast { .. } => "PskbBroadcast",
            WalletCommand::SpeedUp { .. } => "SpeedUp",
            WalletCommand::Tagged { command, .. } => command.kind(),
        }
    }

    /// The wallet file the command acts on, if one.
    pub fn file(&self) -> Option<&str> {
        match self {
            WalletCommand::Tagged { command, .. } => command.file(),
            WalletCommand::RefreshFiles
            | WalletCommand::GenerateMnemonic { .. }
            | WalletCommand::Discover { .. }
            | WalletCommand::Create(_)
            | WalletCommand::ImportFile(_)
            | WalletCommand::FeeRates
            | WalletCommand::Settings(_) => None,
            WalletCommand::Close(file)
            | WalletCommand::Delete(file)
            | WalletCommand::ExportLabels(file)
            | WalletCommand::Open { file, .. }
            | WalletCommand::Rename { file, .. }
            | WalletCommand::ChangeSecret { file, .. }
            | WalletCommand::AddKey { file, .. }
            | WalletCommand::CreateAccount { file, .. }
            | WalletCommand::FindAccounts { file, .. }
            | WalletCommand::ImportXpub { file, .. }
            | WalletCommand::RenameAccount { file, .. }
            | WalletCommand::NewAddress { file, .. }
            | WalletCommand::Rescan { file, .. }
            | WalletCommand::Freeze { file, .. }
            | WalletCommand::Estimate { file, .. }
            | WalletCommand::Send { file, .. }
            | WalletCommand::History { file, .. }
            | WalletCommand::RevealSecret { file, .. }
            | WalletCommand::MarkBackedUp { file, .. }
            | WalletCommand::SetLabel { file, .. }
            | WalletCommand::ImportLabels { file, .. }
            | WalletCommand::ExportHistory { file, .. }
            | WalletCommand::SignMessage { file, .. }
            | WalletCommand::PskbCreate { file, .. }
            | WalletCommand::PskbRead { file, .. }
            | WalletCommand::PskbSign { file, .. }
            | WalletCommand::PskbBroadcast { file, .. }
            | WalletCommand::SpeedUp { file, .. } => Some(file),
        }
    }
}

/// What a request that panicked leaves to undo in `App.wallets`, taken from the
/// command before it runs ([`WalletCommand::panic_cleanup`]): the answer the frontend
/// waits for, so it never looks in progress for good.
#[derive(Clone)]
pub struct PanicCleanup {
    kind: &'static str,
    file: Option<String>,
    /// The request's tag (`WalletCommand::Tagged`), put on the failure notice so the
    /// dialog waiting for it stops waiting.
    request: Option<u64>,
    answer: Awaited,
}

/// The answer a request's frontend waits for.
#[derive(Clone)]
enum Awaited {
    /// Nothing but the busy mark and the error line.
    Nothing,
    /// A send (of this account) that was `Sending`.
    Send(String),
    /// An estimate (for this account) that was `Estimating`.
    Estimate(String),
    SpeedUp,
    Discovery(u64),
    Reveal(u64),
    SignedMessage {
        request: u64,
        address: String,
    },
    Pskb(u64),
}

impl WalletCommand {
    pub fn panic_cleanup(&self) -> PanicCleanup {
        let answer = match self {
            WalletCommand::Tagged { request, command } => {
                return PanicCleanup {
                    request: Some(*request),
                    ..command.panic_cleanup()
                };
            }
            WalletCommand::Send { draft, .. } => Awaited::Send(draft.account.clone()),
            WalletCommand::Estimate { draft, .. } => Awaited::Estimate(draft.account.clone()),
            WalletCommand::SpeedUp { .. } => Awaited::SpeedUp,
            WalletCommand::Discover { request, .. } => Awaited::Discovery(*request),
            WalletCommand::RevealSecret { request, .. } => Awaited::Reveal(*request),
            WalletCommand::SignMessage {
                request, address, ..
            } => Awaited::SignedMessage {
                request: *request,
                address: address.clone(),
            },
            WalletCommand::PskbCreate { request, .. }
            | WalletCommand::PskbRead { request, .. }
            | WalletCommand::PskbSign { request, .. }
            | WalletCommand::PskbBroadcast { request, .. } => Awaited::Pskb(*request),
            _ => Awaited::Nothing,
        };
        PanicCleanup {
            kind: self.kind(),
            file: self.file().map(str::to_string),
            request: None,
            answer,
        }
    }
}

impl PanicCleanup {
    /// The command's name, for the log.
    pub fn kind(&self) -> &'static str {
        self.kind
    }

    /// Answer the request as failed. Only its own wallet is touched: another wallet's
    /// send may be submitting, and calling it failed could have it sent twice.
    pub fn apply(&self, w: &mut WalletsState) {
        const FAILED: &str = "the request failed unexpectedly; see the log";
        let kind = self.kind;
        let mut notice = WalletNotice::new(
            NoticeLevel::Failed,
            format!("The wallet request ({kind}) failed unexpectedly; see the log"),
        );
        notice.request = self.request;
        w.push_notice(notice);
        let key = self.file.as_deref().unwrap_or(NO_FILE);
        w.busy.remove(key);
        match &self.answer {
            Awaited::Nothing => {}
            Awaited::Send(account) => {
                if let Some(status @ SendStatus::Sending { .. }) =
                    w.send.get_mut(&(key.to_string(), account.clone()))
                {
                    *status = SendStatus::Failed(
                        "the request failed unexpectedly: check the history before sending again"
                            .into(),
                    );
                }
            }
            Awaited::Estimate(account) => {
                if let Some(status @ SendStatus::Estimating) =
                    w.send.get_mut(&(key.to_string(), account.clone()))
                {
                    *status = SendStatus::EstimateFailed(FAILED.into());
                }
            }
            Awaited::SpeedUp => {
                if let Some(s) = w.speed_up.as_mut()
                    && Some(&s.file) == self.file.as_ref()
                {
                    s.busy = false;
                    s.error = Some("the request failed unexpectedly: check the history".into());
                }
            }
            Awaited::Discovery(request) => {
                w.discovery = Some(DiscoveryResult {
                    request: *request,
                    last_account_index: None,
                    searched: None,
                    error: Some(FAILED.into()),
                })
            }
            Awaited::Reveal(request) => w.reveal_error = Some((*request, FAILED.into())),
            Awaited::SignedMessage { request, address } => {
                w.signed_message = Some(SignedMessage {
                    request: *request,
                    address: address.clone(),
                    result: Err(FAILED.into()),
                })
            }
            Awaited::Pskb(request) => {
                w.pskb = Some(PskbOutcome {
                    request: *request,
                    result: Err(FAILED.into()),
                })
            }
        }
    }
}

/// Only the command's name: its fields hold secrets, addresses and outpoints.
impl std::fmt::Debug for WalletCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WalletCommand::{}", self.kind())
    }
}

/// The latest estimate per wallet, so a slow one doesn't overwrite a newer one, and
/// whether a send runs, so no estimate lands over its progress.
#[derive(Default)]
pub struct EstimateGenerations(std::sync::Mutex<std::collections::HashMap<String, Generation>>);

#[derive(Default)]
struct Generation {
    latest: u64,
    sending: usize,
}

impl EstimateGenerations {
    /// Start an estimate: `false` (drop it) while a send runs or once a newer one
    /// started (tasks may start out of order).
    fn begin_estimate(&self, file: &str, generation: u64) -> bool {
        let mut map = self.0.lock().unwrap();
        let g = map.entry(file.to_string()).or_default();
        if g.sending > 0 || generation < g.latest {
            return false;
        }
        g.latest = generation;
        true
    }
    fn is_current(&self, file: &str, generation: u64) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(file)
            .is_some_and(|g| g.sending == 0 && g.latest == generation)
    }
    /// Mark a send running until the guard drops: when it returns, panics or is
    /// aborted, so a send that never finished doesn't block estimates for good.
    fn begin_send<'a>(&'a self, file: &str) -> SendRunning<'a> {
        self.0
            .lock()
            .unwrap()
            .entry(file.to_string())
            .or_default()
            .sending += 1;
        SendRunning {
            generations: self,
            file: file.to_string(),
        }
    }
}

/// A send in progress (`EstimateGenerations::begin_send`).
struct SendRunning<'a> {
    generations: &'a EstimateGenerations,
    file: String,
}

impl Drop for SendRunning<'_> {
    fn drop(&mut self) {
        // Not `unwrap`: this may run while a panic unwinds.
        let mut map = match self.generations.0.lock() {
            Ok(m) => m,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(g) = map.get_mut(&self.file) {
            g.sending = g.sending.saturating_sub(1);
        }
    }
}

/// Reports a command's outcome as a notice naming the wallet it acted on (empty for
/// one on no wallet in particular), so a dialog waiting for its own request can tell
/// the answer from another wallet's.
struct Report<'a> {
    app: &'a Arc<RwLock<App>>,
    wallet: String,
    /// The request's tag (`WalletCommand::Tagged`), put on every notice.
    request: Option<u64>,
}

impl Report<'_> {
    fn new<'a>(app: &'a Arc<RwLock<App>>, file: Option<&str>, request: Option<u64>) -> Report<'a> {
        Report {
            app,
            wallet: file.unwrap_or_default().to_string(),
            request,
        }
    }

    async fn push(&self, level: NoticeLevel, text: String) {
        let mut app = self.app.write().await;
        let mut notice = WalletNotice::new(level, text);
        notice.wallet = self.wallet.clone();
        notice.request = self.request;
        app.wallets.push_notice(notice);
        app.mark_dirty();
    }

    async fn fail(&self, what: &str, e: anyhow::Error) {
        // The error may quote an address (a destination on the wrong network): only
        // the debug line keeps it.
        tracing::warn!("wallet: {what}: {}", redact(&format!("{e:#}")));
        tracing::debug!("wallet: {what}: {e:#}");
        self.push(
            NoticeLevel::Failed,
            format!("{what}: {}", friendly_error(&format!("{e:#}"))),
        )
        .await;
    }

    async fn done(&self, notice: impl Into<String>) {
        self.push(NoticeLevel::Done, notice.into()).await;
    }
}

async fn pskb_outcome(app: &Arc<RwLock<App>>, request: u64, result: anyhow::Result<PskbDone>) {
    if let Err(e) = &result {
        tracing::warn!("wallet PSKB: {}", redact(&format!("{e:#}")));
        tracing::debug!("wallet PSKB: {e:#}");
    }
    let mut a = app.write().await;
    a.wallets.pskb = Some(PskbOutcome {
        request,
        result: result.map_err(|e| friendly_error(&format!("{e:#}"))),
    });
    a.mark_dirty();
}

/// Write an export under the exports folder; the notice says where.
async fn export(report: &Report<'_>, path: PathBuf, text: anyhow::Result<String>, what: &str) {
    let written = match text {
        Ok(text) => {
            let p = path.clone();
            tokio::task::spawn_blocking(move || crate::index::export::write(&p, &text))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
        }
        Err(e) => Err(e),
    };
    match written {
        Ok(()) => {
            tracing::info!("wallet {what} exported");
            report
                .done(format!("Exported the {what} to {}", path.display()))
                .await
        }
        Err(e) => report.fail(&format!("Couldn't export the {what}"), e).await,
    }
}

/// Run one command to the end, writing its outcome into `app.wallets`.
pub async fn run(
    reg: Arc<WalletRegistry>,
    app: Arc<RwLock<App>>,
    estimates: Arc<EstimateGenerations>,
    cmd: WalletCommand,
) {
    let (request, cmd) = match cmd {
        WalletCommand::Tagged { request, command } => (Some(request), *command),
        cmd => (None, cmd),
    };
    let report = Report::new(&app, cmd.file(), request);
    match cmd {
        WalletCommand::Tagged { .. } => unreachable!("a tagged command was unwrapped"),
        WalletCommand::RefreshFiles => reg.refresh_files().await,
        WalletCommand::GenerateMnemonic { request, words } => match generate_mnemonic(words) {
            Ok(phrase) => {
                let mut app = app.write().await;
                app.wallets.generated_mnemonic = Some(GeneratedMnemonic { request, phrase });
                app.mark_dirty();
            }
            Err(e) => report.fail("Couldn't make a mnemonic", e).await,
        },
        WalletCommand::Discover {
            request,
            mnemonic,
            passphrase,
        } => {
            let result = while_busy(
                &app,
                NO_FILE,
                "Looking for accounts…",
                reg.discover(
                    mnemonic,
                    passphrase,
                    super::DISCOVER_ADDRESSES,
                    super::DISCOVER_ACCOUNTS,
                ),
            )
            .await;
            let mut app = app.write().await;
            app.wallets.discovery = Some(match result {
                Ok(d) => DiscoveryResult {
                    request,
                    last_account_index: d.last_used.map(u64::from),
                    searched: Some(d.searched()),
                    error: None,
                },
                Err(e) => DiscoveryResult {
                    request,
                    last_account_index: None,
                    searched: None,
                    error: Some(format!("{e:#}")),
                },
            });
            app.mark_dirty();
        }
        WalletCommand::Create(args) => {
            let title = args.title.clone();
            let result = while_busy(&app, NO_FILE, "Creating the wallet…", reg.create(args)).await;
            match result {
                Ok(_) => report.done(format!("Created the wallet “{title}”")).await,
                Err(e) => report.fail("Couldn't create the wallet", e).await,
            }
        }
        WalletCommand::ImportFile(path) => match reg.import_file(&path).await {
            Ok(file) => {
                report
                    .done(format!("Imported `{file}`: open it with its password"))
                    .await
            }
            Err(e) => report.fail("Couldn't import the wallet file", e).await,
        },
        WalletCommand::Open { file, secret } => {
            let result = while_busy(&app, &file, "Opening…", reg.open(&file, secret)).await;
            match result {
                Ok(()) => report.done(format!("Opened `{file}`")).await,
                Err(e) => report.fail(&format!("Couldn't open `{file}`"), e).await,
            }
        }
        WalletCommand::Close(file) => {
            if let Err(e) = reg.close(&file).await {
                report.fail("Closing the wallet", e).await;
            }
        }
        WalletCommand::Rename {
            file,
            title,
            secret,
        } => match reg.rename_wallet(&file, &title, secret).await {
            Ok(()) => report.done("Renamed the wallet").await,
            Err(e) => report.fail("Couldn't rename the wallet", e).await,
        },
        WalletCommand::ChangeSecret { file, old, new } => {
            match reg.change_secret(&file, old, new).await {
                Ok(()) => report.done("Changed the wallet password").await,
                Err(e) => report.fail("Couldn't change the password", e).await,
            }
        }
        WalletCommand::Delete(file) => match reg.delete(&file).await {
            Ok(()) => {
                report
                    .done(format!("Moved `{file}` to the wallets folder's trash"))
                    .await
            }
            Err(e) => report.fail("Couldn't delete the wallet", e).await,
        },
        WalletCommand::AddKey {
            file,
            wallet_secret,
            mnemonic,
            passphrase,
            name,
            accounts,
        } => {
            let result = while_busy(
                &app,
                &file,
                "Adding the key…",
                reg.add_key(&file, wallet_secret, mnemonic, passphrase, name, accounts),
            )
            .await;
            match result {
                Ok(()) => report.done("Added the key").await,
                Err(e) => report.fail("Couldn't add the key", e).await,
            }
        }
        WalletCommand::CreateAccount {
            file,
            wallet_secret,
            key_id,
            passphrase,
            name,
        } => match reg
            .create_account(&file, wallet_secret, &key_id, passphrase, name)
            .await
        {
            Ok(id) => {
                let mut a = app.write().await;
                a.wallets.selected_account.insert(file, id);
                drop(a);
                report.done("Created the account").await
            }
            Err(e) => report.fail("Couldn't create the account", e).await,
        },
        WalletCommand::FindAccounts {
            file,
            wallet_secret,
            key_id,
            passphrase,
        } => {
            let result = while_busy(
                &app,
                &file,
                "Looking for accounts…",
                reg.find_accounts(
                    &file,
                    wallet_secret,
                    &key_id,
                    passphrase,
                    super::DISCOVER_ADDRESSES,
                    super::DISCOVER_ACCOUNTS,
                ),
            )
            .await;
            match result {
                Ok(found) => {
                    report
                        .done(format!(
                            "{} (searched {})",
                            found.summary(),
                            found.discovery.searched()
                        ))
                        .await
                }
                Err(e) => report.fail("Couldn't look for accounts", e).await,
            }
        }
        WalletCommand::ImportXpub {
            file,
            wallet_secret,
            name,
            xpub,
        } => match reg.import_xpub(&file, wallet_secret, name, xpub).await {
            Ok(()) => report.done("Added the watch-only account").await,
            Err(e) => report.fail("Couldn't add the watch-only account", e).await,
        },
        WalletCommand::RenameAccount {
            file,
            account,
            name,
            secret,
        } => match reg.rename_account(&file, &account, name, secret).await {
            Ok(()) => report.done("Renamed the account").await,
            Err(e) => report.fail("Couldn't rename the account", e).await,
        },
        WalletCommand::NewAddress {
            file,
            account,
            chain,
        } => match reg.new_address(&file, &account, chain).await {
            Ok(_) => {
                report
                    .done(format!("Derived a new {} address", chain.label()))
                    .await
            }
            Err(e) => report.fail("Couldn't derive an address", e).await,
        },
        WalletCommand::Rescan {
            file,
            account,
            window,
            depth,
        } => match reg.rescan(&file, &account, window, depth).await {
            Ok(()) => report.done("Scan finished").await,
            Err(e) => report.fail("The scan failed", e).await,
        },
        WalletCommand::Freeze {
            file,
            account,
            outpoints,
            frozen,
        } => {
            let n = outpoints.len();
            match reg.set_frozen(&file, &account, outpoints, frozen).await {
                Ok(()) => {
                    let verb = if frozen { "Froze" } else { "Unfroze" };
                    report
                        .done(format!("{verb} {n} UTXO{}", if n == 1 { "" } else { "s" }))
                        .await
                }
                Err(e) => report.fail("Couldn't save the freeze list", e).await,
            }
        }
        WalletCommand::Estimate {
            file,
            draft,
            generation,
        } => {
            if !estimates.begin_estimate(&file, generation) {
                tracing::debug!(file, generation, "estimate dropped: stale or a send runs");
                return;
            }
            let key = (file.clone(), draft.account.clone());
            {
                let mut a = app.write().await;
                if matches!(a.wallets.send.get(&key), Some(SendStatus::Sending { .. })) {
                    return;
                }
                a.wallets.send.insert(key.clone(), SendStatus::Estimating);
                a.mark_dirty();
            }
            let result = reg.estimate(&file, &draft).await;
            if !estimates.is_current(&file, generation) {
                return;
            }
            let mut a = app.write().await;
            let status = match result {
                Ok(p) => SendStatus::Estimated(Box::new(p)),
                Err(e) => SendStatus::EstimateFailed(friendly_error(&format!("{e:#}"))),
            };
            if matches!(
                a.wallets.send.get(&key),
                Some(SendStatus::Estimating) | None
            ) {
                a.wallets.send.insert(key, status);
            }
            a.mark_dirty();
        }
        WalletCommand::Send {
            file,
            draft,
            preview,
            wallet_secret,
            payment_secret,
        } => {
            // No estimate may land over the send's progress.
            let running = estimates.begin_send(&file);
            let key = (file.clone(), draft.account.clone());
            {
                let mut a = app.write().await;
                a.wallets
                    .send
                    .insert(key.clone(), SendStatus::Sending { submitted: 0 });
                a.mark_dirty();
            }
            let result = reg
                .send(&file, &draft, &preview, wallet_secret, payment_secret)
                .await;
            drop(running);
            let mut a = app.write().await;
            let status = match result {
                Ok(SendResult {
                    txids,
                    error: Some(error),
                    ..
                }) => SendStatus::PartlySent { txids, error },
                Ok(SendResult {
                    txids,
                    fees,
                    amount,
                    error: None,
                }) => SendStatus::Sent {
                    txids,
                    fees,
                    amount,
                },
                Err(e) => {
                    tracing::warn!(file, "wallet send failed: {}", redact(&format!("{e:#}")));
                    tracing::debug!(file, "wallet send failed: {e:#}");
                    SendStatus::Failed(friendly_error(&format!("{e:#}")))
                }
            };
            a.wallets.send.insert(key, status);
            a.mark_dirty();
        }
        WalletCommand::History {
            file,
            account,
            start,
            count,
        } => {
            let key = (file.clone(), account.clone());
            {
                let mut a = app.write().await;
                a.wallets.history.entry(key.clone()).or_default().loading = true;
                a.mark_dirty();
            }
            let result = reg.history(&file, &account, start, count).await;
            let mut a = app.write().await;
            let page = a.wallets.history.entry(key).or_default();
            page.loading = false;
            match result {
                // An older page read for rows that moved since (a first page reloaded
                // meanwhile) would duplicate rows: dropped.
                Ok(_) if start > 0 && start != page.rows.len() as u64 => {}
                Ok((rows, total)) => {
                    if start == 0 {
                        page.rows = rows;
                    } else {
                        page.rows.extend(rows);
                    }
                    page.total = total;
                    page.error = None;
                }
                Err(e) => page.error = Some(format!("{e:#}")),
            }
            a.mark_dirty();
        }
        WalletCommand::FeeRates => {
            if let Ok(rates) = reg.fee_rates().await {
                let mut a = app.write().await;
                a.wallets.fee_rates = Some(rates);
                a.mark_dirty();
            }
        }
        WalletCommand::RevealSecret {
            request,
            file,
            key_id,
            wallet_secret,
            payment_secret,
        } => match reg
            .recovery_secret(&file, &key_id, wallet_secret, payment_secret, request)
            .await
        {
            Ok(revealed) => {
                let mut a = app.write().await;
                a.wallets.revealed = Some(revealed);
                a.wallets.reveal_error = None;
                a.mark_dirty();
            }
            Err(e) => {
                tracing::warn!("wallet: couldn't show the recovery phrase: {e:#}");
                let mut a = app.write().await;
                a.wallets.reveal_error = Some((request, friendly_error(&format!("{e:#}"))));
                a.mark_dirty();
            }
        },
        WalletCommand::MarkBackedUp { file, key_id } => {
            match reg.mark_backed_up(&file, &key_id).await {
                Ok(()) => report.done("Recovery phrase backed up").await,
                Err(e) => report.fail("Couldn't save the backup mark", e).await,
            }
        }
        WalletCommand::Settings(_) => {
            // Saves run one at a time and write what the app holds then (the GUI sets it
            // before asking), so a slow earlier save never lands last with an older value.
            static SAVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            let _saving = SAVING.lock().await;
            let settings = app.read().await.wallets.settings;
            let result = tokio::task::spawn_blocking(move || settings.save()).await;
            let mut a = app.write().await;
            a.wallets.settings_error = match result {
                Ok(Ok(())) => {
                    tracing::info!(
                        auto_lock_minutes = settings.auto_lock_minutes,
                        lock_on_sleep = settings.lock_on_sleep,
                        "wallet settings saved"
                    );
                    None
                }
                Ok(Err(e)) => {
                    tracing::warn!("couldn't save the wallet settings: {e:#}");
                    Some(format!("save: {e:#}"))
                }
                Err(e) => Some(format!("save: {e}")),
            };
            a.mark_dirty();
        }
        WalletCommand::SetLabel {
            file,
            kind,
            key,
            label,
        } => {
            if let Err(e) = reg.set_label(&file, kind, &key, &label).await {
                report.fail("Couldn't save the label", e).await;
            }
        }
        WalletCommand::ImportLabels { file, path } => {
            let text = tokio::fs::read_to_string(&path)
                .await
                .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()));
            let result = match text {
                Ok(t) => reg.import_bip329(&file, &t).await,
                Err(e) => Err(e),
            };
            match result {
                Ok(line) => report.done(line).await,
                Err(e) => report.fail("Couldn't import the labels", e).await,
            }
        }
        WalletCommand::ExportLabels(file) => {
            let path = crate::index::export::export_path(
                &format!("{file}-labels"),
                crate::index::export::ExportFormat::Json,
            )
            .with_extension("jsonl");
            let text = reg.export_bip329(&file).await;
            export(&report, path, text, "labels (BIP329)").await;
        }
        WalletCommand::ExportHistory { file, account } => {
            let name = app
                .read()
                .await
                .wallets
                .open
                .get(&file)
                .and_then(|w| w.account(&account))
                .map(|a| a.display_name())
                .unwrap_or_default();
            let path = crate::index::export::export_path(
                &format!("{file}-{name}-history"),
                crate::index::export::ExportFormat::Csv,
            );
            let text = reg.history_csv(&file, &account).await;
            export(&report, path, text, "history").await;
        }
        WalletCommand::SignMessage {
            request,
            file,
            account,
            address,
            message,
            wallet_secret,
            payment_secret,
        } => {
            let result = reg
                .sign_message(
                    &file,
                    &account,
                    &address,
                    &message,
                    wallet_secret,
                    payment_secret,
                )
                .await;
            let mut a = app.write().await;
            a.wallets.signed_message = Some(SignedMessage {
                request,
                address,
                result: result.map_err(|e| friendly_error(&format!("{e:#}"))),
            });
            a.mark_dirty();
        }
        WalletCommand::PskbCreate {
            request,
            file,
            draft,
            preview,
        } => {
            let result = reg.pskb_create(&file, &draft, &preview).await;
            pskb_outcome(&app, request, result).await;
        }
        WalletCommand::PskbRead {
            request,
            file,
            account,
            text,
        } => {
            let result = reg.pskb_read(&file, &account, &text);
            pskb_outcome(&app, request, result).await;
        }
        WalletCommand::PskbSign {
            request,
            file,
            account,
            text,
            reviewed,
            wallet_secret,
            payment_secret,
        } => {
            let result = reg
                .pskb_sign(
                    &file,
                    &account,
                    &text,
                    &reviewed,
                    wallet_secret,
                    payment_secret,
                )
                .await;
            pskb_outcome(&app, request, result).await;
        }
        WalletCommand::PskbBroadcast {
            request,
            file,
            account,
            text,
            reviewed,
        } => {
            let result = reg.pskb_broadcast(&file, &account, &text, &reviewed).await;
            pskb_outcome(&app, request, result).await;
        }
        WalletCommand::SpeedUp {
            file,
            account,
            txid,
            fee_rate,
            secrets,
            expected,
        } => {
            let submit = secrets.is_some();
            {
                let mut a = app.write().await;
                let s = a.wallets.speed_up.get_or_insert_with(Default::default);
                if s.txid != txid || s.file != file {
                    *s = SpeedUpState::default();
                }
                s.file = file.clone();
                s.txid = txid.clone();
                s.fee_rate = fee_rate;
                s.busy = true;
                s.error = None;
                if !submit {
                    // The quote shown is always the rate's being worked out.
                    s.quote = None;
                }
                a.mark_dirty();
            }
            let result = reg
                .speed_up(&file, &account, &txid, fee_rate, secrets, expected)
                .await;
            let mut a = app.write().await;
            if let Some(s) = a.wallets.speed_up.as_mut().filter(|s| s.txid == txid) {
                s.busy = false;
                match result {
                    Ok((quote, replaced)) => {
                        s.quote = Some(quote);
                        s.replaced_by = replaced;
                    }
                    Err(e) => {
                        if submit {
                            tracing::warn!(
                                file,
                                "wallet speed-up failed: {}",
                                redact(&format!("{e:#}"))
                            );
                            tracing::debug!(file, "wallet speed-up failed: {e:#}");
                        }
                        s.error = Some(friendly_error(&format!("{e:#}")));
                    }
                }
            }
            a.mark_dirty();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_send_that_panics_doesnt_block_estimates() {
        let g = EstimateGenerations::default();
        assert!(g.begin_estimate("w", 1));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _running = g.begin_send("w");
            assert!(!g.begin_estimate("w", 2));
            panic!("in the SDK");
        }));
        assert!(caught.is_err());
        assert!(g.begin_estimate("w", 3));
        assert!(g.is_current("w", 3));
        // Another wallet's send never blocks this one's estimates.
        let _other = g.begin_send("v");
        assert!(g.begin_estimate("w", 4));
    }

    #[test]
    fn a_pskb_request_that_panics_is_answered() {
        let cmd = WalletCommand::PskbRead {
            request: 7,
            file: "w".into(),
            account: "a".into(),
            text: String::new(),
        };
        let mut w = WalletsState::default();
        w.busy.insert("w".into(), "Reading…".into());
        w.send.insert(
            ("v".into(), "a".into()),
            SendStatus::Sending { submitted: 1 },
        );
        cmd.panic_cleanup().apply(&mut w);
        assert!(matches!(
            &w.pskb,
            Some(PskbOutcome {
                request: 7,
                result: Err(_)
            })
        ));
        assert!(w.busy.is_empty());
        assert!(w.notices.iter().any(|n| n.level == NoticeLevel::Failed));
        // Another wallet's send is left alone.
        assert_eq!(
            w.send[&("v".to_string(), "a".to_string())],
            SendStatus::Sending { submitted: 1 }
        );
    }

    #[test]
    fn a_panicked_tagged_request_answers_its_dialog() {
        let cmd = WalletCommand::Tagged {
            request: 42,
            command: Box::new(WalletCommand::Close("w".into())),
        };
        let mut w = WalletsState::default();
        cmd.panic_cleanup().apply(&mut w);
        let notice = w.notices.last().unwrap();
        assert_eq!(notice.level, NoticeLevel::Failed);
        assert_eq!(notice.request, Some(42));
        // An untagged one answers no dialog.
        WalletCommand::Close("w".into())
            .panic_cleanup()
            .apply(&mut w);
        assert_eq!(w.notices.last().unwrap().request, None);
    }

    #[test]
    fn debug_hides_secrets() {
        let cmd = WalletCommand::Open {
            file: "w".into(),
            secret: Secret::from("hunter2"),
        };
        assert_eq!(format!("{cmd:?}"), "WalletCommand::Open");
        let cmd = WalletCommand::AddKey {
            file: "w".into(),
            wallet_secret: Secret::from("pw"),
            mnemonic: Secret::from("abandon ability"),
            passphrase: Some(Secret::from("pass")),
            name: None,
            accounts: 1,
        };
        let s = format!("{cmd:?}");
        assert!(!s.contains("abandon") && !s.contains("pass"));
    }
}
