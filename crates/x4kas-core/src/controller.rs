//! Owns the node connection lifecycle (RPC manager, polling tasks) and executes
//! commands sent from the frontend.

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use tokio::sync::{RwLock, mpsc, oneshot};

use crate::alerts::{AlertHistory, LoadError};
use crate::analytics;
use crate::app::{
    ActiveConnection, AddressView, App, ChainPhase, ConnectionStatus, ExportOrigin, FileFind,
    LogSearch, OpenLogFile,
};
use crate::chain_stream::{self, StreamStart};
use crate::explorer::{
    self, AddressPageData, BlockView, ExplorerPage, PageData, ProtocolPageData, TxView,
};
use crate::format::now_ms;
use crate::index::export::{self, ExportFormat};
use crate::index::query::{self, AddressProfile, Cursor, FlowGraph};
use crate::index::{self, IndexStore, parse_hex};
use crate::labels::{self, LabelBook};
use crate::log_files::{self, LogFile, LogFileInfo, SearchText};
use crate::logging::{
    self, ErrorChange, LogControl, LogLevel, LogSettings, LogSettingsEdit, error_change,
    log_error_change,
};
use crate::polling::{PollingHandles, create_and_start_rpc, start_hashrate_polling};
use crate::query::exec::{self, Cell, ColumnSource, Inputs, QUERY_BUDGET, RunControl};
use crate::query::fields::FieldId;
use crate::query::saved::SavedQueries;
use crate::query::{Entity, Query};
use crate::rpc::client::RpcManager;
use crate::rpc::methods::parse_hash;
use crate::tx_inspect::TransactionProtocol;
use crate::watch::{self, WatchEdit, Watchlists};

/// Rows per page of an address's transactions.
pub const ADDRESS_PAGE: usize = 50;
/// Counterparties shown on an address page.
const ADDRESS_PEERS: usize = 10;
/// Cluster members listed on an address page.
const CLUSTER_MEMBERS: usize = 50;
/// Counterparties followed per node in the flow graph.
pub const FLOW_TOP: usize = 12;
/// Address rows whose balance the node is asked for after a query.
const QUERY_BALANCES_MAX: usize = 200;
/// How often a running query reports its progress to the frontend.
const QUERY_PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// Commands sent from the frontend to the controller task.
pub enum UiCommand {
    /// Stop whatever is running and connect to a remote node (URL or resolver).
    Connect(RemoteTarget),
    /// Stop whatever is running and stay disconnected.
    Disconnect,
    /// Run an RPC method with its arguments and store the result in `app.rpc_explorer`.
    ExecuteRpc {
        method: String,
        args: Vec<String>,
    },
    /// Append the next (older) page of transactions to the address's loaded page
    /// (`app.explorer`'s cache, shown by the info pane or an Explorer tab).
    AddressPage {
        address: String,
        before: Cursor,
    },
    /// Append the next (older) page of a protocol's transactions to its loaded page.
    ProtocolPage {
        protocol: TransactionProtocol,
        before: Cursor,
    },
    /// Load a page into `app.explorer`'s cache (for the info pane or an Explorer tab):
    /// a block from the node, an address's profile, transactions, counterparties and
    /// balance, a transaction from the index, the mempool or the block it is known to
    /// be in, a lookup that may be either a block or a transaction, or a protocol's
    /// transactions from the index.
    ExplorerLoad(ExplorerPage),
    /// Expand the flow graph from `address` by `hops` counterparties (merged into
    /// `app.address.flows`).
    AddressFlows {
        address: String,
        hops: u8,
    },
    /// Load a transaction and its outputs' spenders for the transaction flow window
    /// (`app.sankey`).
    TxSankey {
        txid: String,
        block_hint: Option<String>,
    },
    /// Write an export under `~/.x4kas/exports/`; the outcome lands in
    /// `app.address.export`.
    Export(ExportRequest),
    /// Answer a query against the index; progress and the result land in `app.query`.
    QueryRun {
        query: Query,
        /// The saved query it is run as, if any (named in the result and its export).
        name: Option<String>,
    },
    /// Stop the query in progress.
    QueryCancel,
    /// Replace the saved queries: saved to disk, then `app.query.saved`.
    QueriesSet(SavedQueries),
    /// Change the watchlists: applied to the file (keeping changes another process made
    /// to it), then to `app.watch.lists`; the subscription restarts when the watched
    /// addresses changed.
    WatchEdit(WatchEdit),
    /// Set (or with `None` remove) the user's label for an address.
    SetLabel {
        address: String,
        name: Option<String>,
    },
    /// Fetch the public label list now.
    RefreshLabels,
    /// Change one index setting (an opt-in feature, the retention, the slab width) in the
    /// file; the writer applies the features and retention from its next batch.
    IndexSettingsEdit(crate::config::IndexSettingsEdit),
    /// Discard the index store (and with it the Dashboard's analytics) and rebuild it
    /// from the node, from scratch. Only with a direct node.
    Resync,
    /// Save a change to the logging settings; the level and extra filter apply at once.
    LogSettingsEdit(LogSettingsEdit),
    /// List the log files on disk (`App::logs.files`).
    LogFilesRefresh,
    /// Index a log file for the Health page (`App::logs.open`).
    LogFileOpen(PathBuf),
    /// Index the lines appended to the open log file since (following it).
    LogFileTail,
    /// Find a text in the open log file (an empty one clears the find).
    LogFileFind {
        text: SearchText,
        min: Option<LogLevel>,
    },
    /// Search these log files (`App::logs.search`).
    LogSearch {
        files: Vec<PathBuf>,
        text: SearchText,
        min: Option<LogLevel>,
    },
    LogSearchCancel,
    /// A wallet request: run in a task of its own, the outcome in `app.wallets`.
    Wallet(Box<crate::wallet::WalletCommand>),
    /// Tear everything down; the sender is notified once state has been saved.
    Shutdown(oneshot::Sender<()>),
}

impl UiCommand {
    /// The command's name, for the log (its payload can be large, or name addresses).
    pub fn kind(&self) -> &'static str {
        match self {
            UiCommand::Connect(_) => "Connect",
            UiCommand::Disconnect => "Disconnect",
            UiCommand::ExecuteRpc { .. } => "ExecuteRpc",
            UiCommand::AddressPage { .. } => "AddressPage",
            UiCommand::ProtocolPage { .. } => "ProtocolPage",
            UiCommand::ExplorerLoad(_) => "ExplorerLoad",
            UiCommand::AddressFlows { .. } => "AddressFlows",
            UiCommand::TxSankey { .. } => "TxSankey",
            UiCommand::Export(_) => "Export",
            UiCommand::QueryRun { .. } => "QueryRun",
            UiCommand::QueryCancel => "QueryCancel",
            UiCommand::QueriesSet(_) => "QueriesSet",
            UiCommand::WatchEdit(_) => "WatchEdit",
            UiCommand::SetLabel { .. } => "SetLabel",
            UiCommand::RefreshLabels => "RefreshLabels",
            UiCommand::IndexSettingsEdit(_) => "IndexSettingsEdit",
            UiCommand::Resync => "Resync",
            UiCommand::LogSettingsEdit(_) => "LogSettingsEdit",
            UiCommand::LogFilesRefresh => "LogFilesRefresh",
            UiCommand::LogFileOpen(_) => "LogFileOpen",
            UiCommand::LogFileTail => "LogFileTail",
            UiCommand::LogFileFind { .. } => "LogFileFind",
            UiCommand::LogSearch { .. } => "LogSearch",
            UiCommand::LogSearchCancel => "LogSearchCancel",
            UiCommand::Wallet(_) => "Wallet",
            UiCommand::Shutdown(_) => "Shutdown",
        }
    }
}

pub type CommandSender = mpsc::UnboundedSender<UiCommand>;

/// What `UiCommand::Export` writes.
#[derive(Debug, Clone, PartialEq)]
pub enum ExportRequest {
    /// Every indexed transaction of an address (up to `export::EXPORT_MAX_ROWS`).
    Transactions {
        address: String,
        format: ExportFormat,
    },
    /// A flow graph as the frontend shows it (collapsed or not), named after its roots.
    Flows {
        graph: FlowGraph,
        roots: Vec<String>,
        format: ExportFormat,
    },
    /// A block as the Explorer shows it, as JSON.
    Block(Box<BlockView>),
    /// A query's result as the Query tab shows it, named after the query.
    Query {
        name: String,
        text: String,
        result: Box<exec::ResultSet>,
        format: ExportFormat,
    },
}

/// A node reached over the network: a wRPC URL or the public resolver.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteTarget {
    /// wRPC URL, or `None` to let the public resolver pick a node.
    pub url: Option<String>,
    pub network: String,
}

pub struct ControllerArgs {
    /// Connect here on startup (from `--url`).
    pub remote: Option<RemoteTarget>,
    pub refresh_interval_ms: u64,
    /// How far back the chain stream (analytics and the address index) fills in on a
    /// direct node; `None` for everything the node retains.
    pub backfill: Option<Duration>,
    /// Changes the running log filter (`None`: logging didn't start).
    pub log: Option<LogControl>,
    /// Tasks that live as long as the app (the health sampler), outlasting connection
    /// switches: aborted and awaited on shutdown.
    pub app_tasks: Vec<tokio::task::JoinHandle<()>>,
}

struct Controller {
    app: Arc<RwLock<App>>,
    /// Applies the log settings' level and filter while running.
    log: Option<LogControl>,
    refresh_interval_ms: u64,
    backfill: Option<Duration>,
    /// The node to connect to, if any.
    remote: Option<RemoteTarget>,
    rpc: Option<Arc<RpcManager>>,
    /// The address index of the current direct connection, for queries.
    index: Option<Arc<IndexStore>>,
    polling: PollingHandles,
    /// The query being answered (`UiCommand::QueryRun`): it reads the store, so a
    /// connection switch cancels it and waits for it before closing the store.
    query_task: Option<tokio::task::JoinHandle<()>>,
    /// The Health page's file work (listing, opening, finding, searching): blocking
    /// tasks, cancelled and awaited on shutdown.
    log_tasks: tokio::task::JoinSet<()>,
    /// Cancels the file being opened, the find and the search in progress.
    log_cancel: LogCancel,
    /// The last find's number: never reused, so a cancelled find still running can't
    /// answer for a later one (a find that didn't start, or a newly opened file, leaves
    /// no number behind in `App` to count on from).
    log_find_generation: u64,
    /// The network whose alert history `App` shows, and its revision when last saved.
    alerts_network: Option<String>,
    alerts_saved_rev: u64,
    /// `ControllerArgs::app_tasks`.
    app_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The open wallets. They outlive connection switches (rebound to the new node).
    wallets: Arc<crate::wallet::WalletRegistry>,
    wallet_estimates: Arc<crate::wallet::EstimateGenerations>,
    /// Wallet requests in progress: not aborted by a switch (one may be writing a wallet
    /// file), awaited on shutdown.
    wallet_tasks: tokio::task::JoinSet<()>,
}

/// How a failed save of the alert history starts, so a later save clears it.
const SAVE_ERROR: &str = "Couldn't save the alert history";

/// How long shutdown waits for wallet requests in progress.
const WALLET_PATIENCE: Duration = Duration::from_secs(10);

/// How often the alert history is written when it changed.
const ALERTS_SAVE_EVERY: Duration = Duration::from_secs(2);

/// Spawn the controller on the given runtime and return the command channel.
pub fn spawn(
    rt: &tokio::runtime::Handle,
    app: Arc<RwLock<App>>,
    args: ControllerArgs,
) -> CommandSender {
    let (tx, rx) = mpsc::unbounded_channel();
    let wallet_network = match &args.remote {
        Some(target) => target.network.clone(),
        None => {
            crate::config::ConnectionSettings::load()
                .unwrap_or_default()
                .network
        }
    };
    let mut app_tasks = args.app_tasks;
    let wallets = crate::wallet::WalletRegistry::new(app.clone(), wallet_network);
    // Auto-lock runs here, not in the GUI's frames: a minimized window draws none. It
    // closes the wallets through the registry itself, not the command channel: a
    // controller held up (a save waiting on a lock another process holds, a slow
    // request) must never keep a wallet open past its lock time.
    app_tasks.push(rt.spawn(auto_lock(app.clone(), wallets.clone())));
    let controller = Controller {
        wallets,
        wallet_estimates: Default::default(),
        wallet_tasks: tokio::task::JoinSet::new(),
        app,
        refresh_interval_ms: args.refresh_interval_ms,
        backfill: args.backfill,
        remote: args.remote,
        rpc: None,
        index: None,
        polling: PollingHandles::default(),
        query_task: None,
        alerts_network: None,
        alerts_saved_rev: 0,
        log: args.log,
        log_tasks: tokio::task::JoinSet::new(),
        log_cancel: LogCancel::default(),
        log_find_generation: 0,
        app_tasks,
    };
    rt.spawn(controller.run(rx));
    tx
}

/// Lock (close) the open wallets after the idle period the wallet settings set, or when
/// the machine wakes from sleep. Input is what the GUI counts in
/// `WalletsState::input_seq`; a lock bumps `lock_seq` for the GUI to drop its secrets.
async fn auto_lock(app: Arc<RwLock<App>>, wallets: Arc<crate::wallet::WalletRegistry>) {
    use crate::wallet::{AutoLock, WalletNotice, clocks};
    let (awake, total) = clocks();
    let mut clock = AutoLock::new(awake, total);
    let mut seen_input = app.read().await.wallets.input_seq;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let (awake, total) = clocks();
        let mut a = app.write().await;
        let input = a.wallets.input_seq != seen_input;
        seen_input = a.wallets.input_seq;
        let Some(reason) = clock.tick(awake, total, input, &a.wallets.settings) else {
            continue;
        };
        // Shown phrases go, wallets open or not (a create wizard may be showing new
        // words); the GUI drops typed passwords on `lock_seq`.
        a.wallets.lock_seq += 1;
        a.wallets.revealed = None;
        a.wallets.generated_mnemonic = None;
        let open: Vec<String> = a.wallets.open.keys().cloned().collect();
        if !open.is_empty() {
            tracing::info!("{}", reason.text());
            a.wallets.push_notice(WalletNotice {
                seq: 0,
                wallet: String::new(),
                account: None,
                text: reason.text(),
                txid: None,
            });
        }
        a.mark_dirty();
        drop(a);
        // Each in a task of its own, not aborted with this one: a close cut short at
        // shutdown would leave the wallet half closed (shutdown then closes the rest).
        // A close waits for a send in progress (`quiesce`), never for the controller.
        for file in open {
            let wallets = wallets.clone();
            tokio::spawn(async move {
                if let Err(e) = wallets.close(&file).await {
                    tracing::warn!(file, "auto-lock closing the wallet: {e:#}");
                }
            });
        }
    }
}

impl Controller {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<UiCommand>) {
        {
            let mut app = self.app.write().await;
            app.watch.lists = Watchlists::load().unwrap_or_else(|e| {
                tracing::warn!("couldn't load the watchlists: {e:#}");
                Watchlists::default()
            });
            app.watch.lists.ensure_default();
            app.labels = Arc::new(labels::LabelBook::load());
            match crate::config::IndexSettings::load_with_warning() {
                Ok((settings, warning)) => {
                    app.index_settings = settings;
                    if let Some(w) = &warning {
                        tracing::warn!("{}: {w}", crate::config::IndexSettings::path().display());
                    }
                    app.index_settings_error = warning.map(|w| {
                        format!("{}: {w}", crate::config::IndexSettings::path().display())
                    });
                }
                Err(e) => {
                    tracing::warn!("couldn't load the index settings: {e:#}");
                    app.index_settings_error = Some(format!("load index settings: {e}"));
                }
            }
            let (settings, warnings) = LogSettings::load_with_warnings().unwrap_or_else(|e| {
                (
                    LogSettings::default(),
                    vec![("", format!("{e:#}: using defaults"))],
                )
            });
            app.logs.settings = settings;
            app.logs.error = crate::config::join_warnings(&warnings);
            app.logs.env_override = match self.log.as_ref().map(|l| &l.source) {
                Some(logging::FilterSource::Env(var)) => Some(var),
                _ => None,
            };
            app.logs.live = self.log.is_some() && app.logs.env_override.is_none();
            match SavedQueries::load() {
                Ok(list) => app.query.saved = list,
                Err(e) => {
                    tracing::warn!("couldn't load the saved queries: {e:#}");
                    app.query.save_error = Some(format!("load queries: {e}"));
                }
            }
        }
        // The alerts of the network about to connect, else of the last one picked.
        let network = match &self.remote {
            Some(target) => target.network.clone(),
            None => {
                crate::config::ConnectionSettings::load()
                    .unwrap_or_default()
                    .network
            }
        };
        self.load_alerts(&network).await;
        {
            let (settings, warning) = crate::wallet::WalletSettings::load();
            if let Some(w) = &warning {
                tracing::warn!("{w}");
            }
            let mut app = self.app.write().await;
            app.wallets.settings = settings;
            app.wallets.settings_error = warning;
        }
        self.wallets.refresh_files().await;
        // Connect on startup if `--url` was given; otherwise wait for the user to pick.
        self.connect_remote().await;
        if let Some(target) = self.remote.clone() {
            self.wallets.set_target(Some(target)).await;
        }

        let mut save_alerts = tokio::time::interval(ALERTS_SAVE_EVERY);
        save_alerts.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let cmd = tokio::select! {
                cmd = rx.recv() => cmd,
                _ = save_alerts.tick() => {
                    self.save_alerts().await;
                    continue;
                }
            };
            let Some(cmd) = cmd else { break };
            tracing::debug!(command = cmd.kind(), "ui command");
            match cmd {
                UiCommand::Connect(target) => self.connect(target).await,
                UiCommand::Disconnect => self.disconnect().await,
                UiCommand::ExecuteRpc { method, args } => self.execute_rpc(method, args),
                UiCommand::AddressPage { address, before } => {
                    self.address_page(address, before).await
                }
                UiCommand::ProtocolPage { protocol, before } => {
                    self.protocol_page(protocol, before).await
                }
                UiCommand::ExplorerLoad(page) => self.explorer_load(page).await,
                UiCommand::AddressFlows { address, hops } => self.address_flows(address, hops),
                UiCommand::TxSankey { txid, block_hint } => self.tx_sankey(txid, block_hint),
                UiCommand::Export(request) => self.export(request).await,
                UiCommand::QueryRun { query, name } => self.query_run(query, name).await,
                UiCommand::QueryCancel => self.query_cancel().await,
                UiCommand::QueriesSet(list) => self.queries_set(list).await,
                UiCommand::WatchEdit(edit) => self.edit_watchlists(edit).await,
                UiCommand::SetLabel { address, name } => self.set_label(address, name).await,
                UiCommand::RefreshLabels => self.refresh_labels(),
                UiCommand::IndexSettingsEdit(edit) => self.index_settings_edit(edit).await,
                UiCommand::Resync => self.resync().await,
                UiCommand::LogSettingsEdit(edit) => self.log_settings_edit(edit).await,
                UiCommand::LogFilesRefresh => self.log_files_refresh(),
                UiCommand::LogFileOpen(path) => self.log_file_open(path).await,
                UiCommand::LogFileTail => self.log_file_tail(),
                UiCommand::LogFileFind { text, min } => self.log_file_find(text, min).await,
                UiCommand::LogSearch { files, text, min } => {
                    self.log_search(files, text, min).await
                }
                UiCommand::LogSearchCancel => self.log_cancel.search.store(true, Ordering::Relaxed),
                UiCommand::Wallet(cmd) => self.wallet_command(*cmd),
                UiCommand::Shutdown(done) => {
                    tracing::info!("shutting down");
                    let started = Instant::now();
                    self.stop_app_tasks().await;
                    self.stop_log_tasks().await;
                    self.stop_wallets().await;
                    self.stop_all().await;
                    self.save_alerts().await;
                    tracing::info!(ms = started.elapsed().as_millis() as u64, "shut down");
                    let _ = done.send(());
                    return;
                }
            }
        }
        // Frontend dropped the channel without an explicit shutdown.
        tracing::info!("frontend gone: stopping");
        self.stop_app_tasks().await;
        self.stop_log_tasks().await;
        self.stop_wallets().await;
        self.stop_all().await;
        self.save_alerts().await;
    }

    /// Run a wallet request in a task of its own.
    fn wallet_command(&mut self, cmd: crate::wallet::WalletCommand) {
        tracing::debug!(command = cmd.kind(), "wallet command");
        while self.wallet_tasks.try_join_next().is_some() {}
        let kind = cmd.kind();
        let file = cmd.file().map(str::to_string);
        let app = self.app.clone();
        let run = crate::wallet::commands::run(
            self.wallets.clone(),
            self.app.clone(),
            self.wallet_estimates.clone(),
            cmd,
        );
        self.wallet_tasks.spawn(async move {
            use futures::FutureExt;
            // A panic (in the SDK, say) must not leave the request looking in progress.
            // Only this request's wallet is touched: another wallet's send may be
            // submitting, and calling it failed could have it sent twice.
            if std::panic::AssertUnwindSafe(run).catch_unwind().await.is_err() {
                tracing::error!(command = kind, "wallet request panicked");
                let mut a = app.write().await;
                a.wallets.error = Some(format!("The wallet request ({kind}) failed unexpectedly; see the log"));
                let key = file.clone().unwrap_or_default();
                if let Some(status) = a.wallets.send.get_mut(&key) {
                    match (kind, &*status) {
                        ("Send", crate::wallet::SendStatus::Sending { .. }) => {
                            *status = crate::wallet::SendStatus::Failed(
                                "the request failed unexpectedly: check the history before sending again".into(),
                            )
                        }
                        ("Estimate", crate::wallet::SendStatus::Estimating) => {
                            *status = crate::wallet::SendStatus::EstimateFailed(
                                "the estimate failed unexpectedly; see the log".into(),
                            )
                        }
                        _ => {}
                    }
                }
                a.wallets.busy.remove(&key);
                if kind == "SpeedUp"
                    && let Some(s) = a.wallets.speed_up.as_mut()
                    && Some(&s.file) == file.as_ref()
                {
                    s.busy = false;
                    s.error = Some("the request failed unexpectedly: check the history".into());
                }
                a.mark_dirty();
            }
        });
    }

    /// Let the wallet requests in progress finish (a send, a file being written), up to a
    /// limit, then close every wallet.
    async fn stop_wallets(&mut self) {
        let wait = async { while self.wallet_tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(WALLET_PATIENCE, wait).await.is_err() {
            tracing::warn!("wallet requests still running at shutdown: aborted");
            self.wallet_tasks.abort_all();
            while self.wallet_tasks.join_next().await.is_some() {}
        }
        self.wallets.close_all().await;
    }

    /// Abort the tasks that live as long as the app and wait for them to end.
    async fn stop_app_tasks(&mut self) {
        for task in self.app_tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
    }

    /// Show `network`'s alert history, first saving the one shown if it is another
    /// network's.
    async fn load_alerts(&mut self, network: &str) {
        if self.alerts_network.as_deref() == Some(network) {
            return;
        }
        self.save_alerts().await;
        let owned = network.to_string();
        let loaded = tokio::task::spawn_blocking(move || AlertHistory::load(&owned))
            .await
            .unwrap_or_else(|e| Err(LoadError::Kept(anyhow!("alert history task: {e}"))));
        let mut app = self.app.write().await;
        let (history, error, may_save) = match loaded {
            Ok(history) => (history, None, true),
            Err(e @ LoadError::SetAside(..)) => (AlertHistory::default(), Some(e), true),
            Err(e @ LoadError::Kept(_)) => (AlertHistory::default(), Some(e), false),
        };
        match &error {
            Some(e) => tracing::warn!(network, "couldn't load the alert history: {e}"),
            None => tracing::debug!(network, "loaded the alert history"),
        }
        history.restore(&mut app);
        app.watch.history_error = error.map(|e| format!("Couldn't load the alert history: {e}"));
        self.alerts_saved_rev = AlertHistory::revision(&app);
        // A file that couldn't be read or moved aside is never written over.
        self.alerts_network = may_save.then(|| network.to_string());
    }

    /// Write the alert history if it changed since it was last written.
    async fn save_alerts(&mut self) {
        let Some(network) = self.alerts_network.clone() else {
            return;
        };
        let (history, rev) = {
            let app = self.app.read().await;
            let rev = AlertHistory::revision(&app);
            if rev == self.alerts_saved_rev {
                return;
            }
            (AlertHistory::of(&app), rev)
        };
        let saved = tokio::task::spawn_blocking({
            let network = network.clone();
            move || history.save(&network)
        })
        .await
        .map_err(|e| anyhow!("alert history task: {e}"))
        .and_then(|r| r);
        let mut app = self.app.write().await;
        let error = saved.err().map(|e| format!("{SAVE_ERROR}: {e:#}"));
        // Retried every few seconds: logged when it changes. `history_error` also
        // holds a load error, which isn't this.
        let before = app
            .watch
            .history_error
            .as_deref()
            .filter(|e| e.starts_with(SAVE_ERROR));
        let change = error_change(before, error.as_deref());
        log_error_change!(tracing::Level::WARN, change, "alert history save", network = %network);
        match error {
            None => {
                self.alerts_saved_rev = rev;
                if change == ErrorChange::Recovered {
                    app.watch.history_error = None;
                    app.mark_dirty();
                }
            }
            Some(error) => {
                app.watch.history_error = Some(error);
                app.mark_dirty();
            }
        }
    }

    async fn connect(&mut self, target: RemoteTarget) {
        tracing::info!(
            node = target.url.as_deref().unwrap_or("public resolver"),
            network = %target.network,
            "switching connection"
        );
        self.stop_all().await;
        self.remote = Some(target.clone());
        self.connect_remote().await;
        self.wallets.set_target(Some(target)).await;
    }

    async fn disconnect(&mut self) {
        tracing::info!("disconnecting");
        self.stop_all().await;
        self.remote = None;
        self.wallets.set_target(None).await;
    }

    /// Connect to `self.remote`. The chain stream (analytics and the address index)
    /// needs a direct node, so it is only started for a URL, not for the resolver.
    async fn connect_remote(&mut self) {
        let Some(target) = self.remote.clone() else {
            return;
        };
        self.load_alerts(&target.network).await;
        {
            let mut app = self.app.write().await;
            app.connection = match target.url {
                Some(ref url) => ActiveConnection::Url(url.clone()),
                None => ActiveConnection::Resolver,
            };
            app.node.set_status(ConnectionStatus::Connecting);
            app.mark_dirty();
        }

        match create_and_start_rpc(
            target.url.as_deref(),
            &target.network,
            &self.app,
            self.refresh_interval_ms,
            &mut self.polling,
        ) {
            Ok(rpc) => {
                start_hashrate_polling(&rpc, &self.app, &mut self.polling);
                if target.url.is_some() {
                    self.start_chain_stream(&rpc, &target.network).await;
                }
                watch::start_watch(&rpc, &self.app, &mut self.polling, &target.network, true);
                self.rpc = Some(rpc);
            }
            Err(e) => {
                tracing::error!("couldn't create the RPC client: {e:#}");
                let mut app = self.app.write().await;
                app.node.set_status(ConnectionStatus::Error(e.to_string()));
                app.node.last_error = Some(e.to_string());
                app.mark_dirty();
            }
        }
    }

    /// Open the index store (importing the analytics cache of earlier versions on first
    /// launch), start the writer thread, which also carries the analytics engine, and the
    /// chain stream that feeds it from the index position. If the store can't be opened
    /// (another x4kas process holds it), nothing runs and the status says why.
    async fn start_chain_stream(&mut self, rpc: &Arc<RpcManager>, network: &str) {
        {
            let mut app = self.app.write().await;
            app.chain.set_phase(ChainPhase::Opening);
            app.mark_dirty();
        }
        let network_owned = network.to_string();
        // The width of a new index's slabs (one on disk keeps its own), and how long it
        // keeps data, which may widen the backfill.
        let settings = self.app.read().await.index_settings;
        let slab_hours = settings.slab_hours;
        let opened = tokio::task::spawn_blocking(move || {
            let store = IndexStore::open(&network_owned, slab_hours)?;
            // Best effort: a cache that can't be imported is just stale.
            if let Err(e) =
                index::analytics::import_legacy_cache(&store, &analytics::legacy_cache_path())
            {
                tracing::warn!("couldn't import the legacy analytics cache: {e:#}");
            }
            Ok::<_, anyhow::Error>(store)
        })
        .await
        .map_err(|e| anyhow!("index open task: {e}"))
        .and_then(|r| r);
        let store = match opened {
            Ok(store) => Arc::new(store),
            Err(e) => return self.chain_failed(e).await,
        };
        let labels = self.app.read().await.labels.clone();
        let sink = match index::task::start_writer(
            store.clone(),
            labels,
            self.app.clone(),
            &mut self.polling,
        ) {
            Ok(sink) => sink,
            Err(e) => return self.chain_failed(e).await,
        };
        self.index = Some(store.clone());
        self.wallets.set_index(Some(&store));
        // Watched saved queries re-run as the index moves.
        crate::query::watch::start_query_watch(store, self.app.clone(), &mut self.polling);

        chain_stream::start_chain_stream(
            rpc,
            &self.app,
            &mut self.polling,
            StreamStart {
                position: sink.stream_position(),
                backfill: StreamStart::backfill_for(self.backfill, settings.retention),
            },
            vec![sink.sender],
        );
    }

    /// Stop the chain pipeline, delete the index from disk and start the pipeline again,
    /// so it rebuilds from the pruning point with nothing carried over. Node polling, the
    /// hashrate and the watchlist keep running.
    async fn resync(&mut self) {
        let Some(rpc) = self.rpc.clone() else {
            return;
        };
        let Some(network) = self
            .remote
            .as_ref()
            .filter(|r| r.url.is_some())
            .map(|r| r.network.clone())
        else {
            return;
        };
        tracing::info!(network, "resync: deleting the index to rebuild it");
        self.polling.stop_chain().await;
        self.stop_query().await;
        self.index = None;
        self.wallets.set_index(None);
        {
            let mut app = self.app.write().await;
            app.clear_chain_data();
            app.query.clear();
            app.chain.set_phase(ChainPhase::Opening);
            app.mark_dirty();
        }
        let discarded = {
            let network = network.clone();
            tokio::task::spawn_blocking(move || index::discard(&network))
                .await
                .map_err(|e| anyhow!("index discard task: {e}"))
                .and_then(|r| r)
        };
        if let Err(e) = discarded {
            return self.chain_failed(e).await;
        }
        self.start_chain_stream(&rpc, &network).await;
    }

    async fn chain_failed(&mut self, e: anyhow::Error) {
        let mut app = self.app.write().await;
        app.chain.set_phase(ChainPhase::Error(format!("{e:#}")));
        app.mark_dirty();
    }

    /// Stop polling and clear all node data.
    async fn stop_all(&mut self) {
        let started = Instant::now();
        self.polling.abort_all();
        self.stop_query().await;
        self.index = None;
        self.wallets.set_index(None);
        // The writer finishes its batch and releases the store before we go on, so a
        // reconnect can reopen it.
        self.polling.stop_index().await;
        if let Some(rpc) = self.rpc.take()
            && let Err(e) = rpc.disconnect().await
        {
            tracing::debug!("disconnect: {e:#}");
        }
        tracing::debug!(
            ms = started.elapsed().as_millis() as u64,
            "stopped every task"
        );

        let mut app = self.app.write().await;
        app.clear_node_data();
        app.connection = ActiveConnection::None;
        app.mark_dirty();
    }

    /// Run `request` against the current RPC manager in a tracked task (aborted by a
    /// connection switch, so a late reply can't land in the next node's data), then
    /// hand its result to `apply` under the app write lock.
    fn spawn_rpc<T, F>(
        &mut self,
        request: impl FnOnce(Arc<RpcManager>) -> F + Send + 'static,
        apply: impl FnOnce(&mut App, Result<T>) + Send + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let rpc = self.rpc.clone();
        let app = self.app.clone();
        self.polling.spawn_request(async move {
            let result = match rpc {
                Some(rpc) => request(rpc).await,
                None => Err(anyhow!("not connected")),
            };
            let mut app = app.write().await;
            apply(&mut app, result);
            app.mark_dirty();
        });
    }

    fn execute_rpc(&mut self, method: String, args: Vec<String>) {
        self.spawn_rpc(
            move |rpc| async move { rpc.execute_rpc_call(&method, &args).await },
            |app, result| {
                // The result viewer shows JSON, errors included.
                let response = result.unwrap_or_else(|e| error_json(&e));
                app.rpc_explorer.set_response(Some(response));
                app.rpc_explorer.is_loading = false;
            },
        );
    }

    async fn address_page(&mut self, address: String, before: Cursor) {
        let store = self.index.clone();
        let key = address.clone();
        {
            // One page at a time: the button shows a spinner meanwhile.
            let mut app = self.app.write().await;
            match app.explorer.address_page_mut(&key) {
                Some(data) if data.loading_more => return,
                Some(data) => data.loading_more = true,
                None => return,
            }
            app.mark_dirty();
        }
        self.spawn_rpc(
            move |_rpc| async move {
                let store = store.ok_or_else(|| anyhow!("no address index"))?;
                tokio::task::spawn_blocking(move || {
                    let id = store
                        .lookup(&address)?
                        .ok_or_else(|| anyhow!("address not indexed"))?;
                    query::transactions(&store, id, Some(before), ADDRESS_PAGE)
                })
                .await
                .map_err(|e| anyhow!("address page task: {e}"))?
            },
            move |app, result| {
                let result = result.map_err(|e| format!("{e:#}"));
                if let Some(data) = app.explorer.address_page_mut(&key) {
                    data.loading_more = false;
                    match result {
                        Ok(page) => {
                            data.view.page.append(page, |t| &t.txid);
                            data.error = None;
                        }
                        Err(e) => data.error = Some(e),
                    }
                }
            },
        );
    }

    async fn protocol_page(&mut self, protocol: TransactionProtocol, before: Cursor) {
        let store = self.index.clone();
        {
            let mut app = self.app.write().await;
            match app.explorer.protocol_page_mut(protocol) {
                Some(data) if data.loading_more => return,
                Some(data) => data.loading_more = true,
                None => return,
            }
            app.mark_dirty();
        }
        self.spawn_rpc(
            move |_rpc| async move {
                let store = store.ok_or_else(|| anyhow!("no address index"))?;
                tokio::task::spawn_blocking(move || {
                    query::protocol_transactions(&store, protocol, Some(before), ADDRESS_PAGE)
                })
                .await
                .map_err(|e| anyhow!("protocol page task: {e}"))?
            },
            move |app, result| {
                let result = result.map_err(|e| format!("{e:#}"));
                if let Some(data) = app.explorer.protocol_page_mut(protocol) {
                    data.loading_more = false;
                    match result {
                        Ok(page) => {
                            data.page.append(page, |t| &t.txid);
                            data.error = None;
                        }
                        Err(e) => data.error = Some(e),
                    }
                }
            },
        );
    }

    /// Load an Explorer page; the outcome lands in `app.explorer`'s cache.
    async fn explorer_load(&mut self, page: ExplorerPage) {
        let store = self.index.clone();
        let key = page.clone();
        let done = move |app: &mut App, result: Result<PageData>| {
            app.explorer
                .set_loaded(key, result.map_err(|e| format!("{e:#}")));
        };
        match page {
            ExplorerPage::Home => {}
            ExplorerPage::Block(hash) => self.spawn_rpc(
                move |rpc| async move { block_view(rpc, store, hash).await.map(PageData::Block) },
                done,
            ),
            ExplorerPage::Address(address) => {
                let labels = self.app.read().await.labels.clone();
                self.spawn_rpc(
                    move |rpc| async move {
                        let view = address_view(rpc, store, labels, address).await?;
                        Ok(PageData::Address(AddressPageData {
                            view,
                            loading_more: false,
                            error: None,
                        }))
                    },
                    done,
                );
            }
            ExplorerPage::Transaction { txid, block } => self.spawn_rpc(
                move |rpc| async move {
                    tx_view(rpc, store, txid, block)
                        .await
                        .map(PageData::Transaction)
                },
                done,
            ),
            ExplorerPage::Protocol(protocol) => self.spawn_rpc(
                move |_rpc| async move {
                    let store = store.ok_or_else(|| {
                        anyhow!(
                            "Protocol transactions need a direct node connection (a URL), not the resolver"
                        )
                    })?;
                    tokio::task::spawn_blocking(move || {
                        let page =
                            query::protocol_transactions(&store, protocol, None, ADDRESS_PAGE)?;
                        Ok(PageData::Protocol(ProtocolPageData {
                            protocol,
                            page,
                            loading_more: false,
                            error: None,
                        }))
                    })
                    .await
                    .map_err(|e| anyhow!("protocol page task: {e}"))?
                },
                done,
            ),
            ExplorerPage::Lookup(ref id) => {
                let (lookup, id) = (page.clone(), id.clone());
                self.spawn_rpc(
                    move |rpc| async move {
                        // A block first: the node answers at once; a transaction may
                        // need the index, the mempool and a block hint.
                        if let Ok(block) = block_view(rpc.clone(), store.clone(), id.clone()).await
                        {
                            return Ok((ExplorerPage::Block(id), PageData::Block(block)));
                        }
                        match tx_view(rpc, store, id.clone(), None).await {
                            Ok(tx) => {
                                Ok((ExplorerPage::transaction(&id), PageData::Transaction(tx)))
                            }
                            Err(e) => Err(anyhow!(
                                "No block has this hash, and no transaction has this id: {e:#}"
                            )),
                        }
                    },
                    move |app, result| match result {
                        Ok((target, data)) => app.explorer.resolve(lookup, target, data),
                        Err(e) => app.explorer.set_loaded(lookup, Err(format!("{e:#}"))),
                    },
                );
            }
        }
    }

    fn address_flows(&mut self, address: String, hops: u8) {
        let store = self.index.clone();
        self.spawn_rpc(
            move |_rpc| async move {
                let store = store.ok_or_else(|| {
                    anyhow!(
                        "The flow graph needs a direct node connection (a URL), not the resolver"
                    )
                })?;
                tokio::task::spawn_blocking(move || {
                    let id = store
                        .lookup(&address)?
                        .ok_or_else(|| anyhow!("address not seen in the indexed window"))?;
                    query::flows(&store, &[id], hops, FLOW_TOP)
                })
                .await
                .map_err(|e| anyhow!("flow task: {e}"))?
            },
            |app, result| {
                app.address
                    .flows
                    .set_result(result.map_err(|e| format!("{e:#}")));
            },
        );
    }

    /// The transaction flow window's data: the transaction as the Explorer shows it,
    /// and from the index which transaction spent each output.
    fn tx_sankey(&mut self, txid: String, block_hint: Option<String>) {
        let store = self.index.clone();
        let id = txid.clone();
        self.spawn_rpc(
            move |rpc| async move {
                let view = tx_view(rpc, store.clone(), id.clone(), block_hint).await?;
                let spenders = match (store, parse_hex(&id)) {
                    (Some(store), Some(hash)) => {
                        tokio::task::spawn_blocking(move || query::spenders(&store, &hash))
                            .await
                            .map_err(|e| anyhow!("spender lookup task: {e}"))??
                    }
                    _ => Vec::new(),
                };
                Ok((view, spenders))
            },
            move |app, result| {
                app.sankey
                    .set_result(&txid, result.map_err(|e| format!("{e:#}")));
            },
        );
    }

    /// Write the export in a blocking task (the store and the disk are synchronous).
    async fn export(&mut self, request: ExportRequest) {
        let store = self.index.clone();
        let origin = match &request {
            ExportRequest::Transactions { address, .. } => ExportOrigin::Address(address.clone()),
            ExportRequest::Flows { .. } => ExportOrigin::Flows,
            ExportRequest::Block(view) => ExportOrigin::Block(view.hash.clone()),
            ExportRequest::Query { name, .. } => ExportOrigin::Query(name.clone()),
        };
        let labels = {
            let mut app = self.app.write().await;
            app.address.export.start(origin);
            app.mark_dirty();
            app.labels.clone()
        };
        let app = self.app.clone();
        self.polling.spawn_request(async move {
            let result = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
                let (path, contents) = match request {
                    ExportRequest::Transactions { address, format } => {
                        let store = store.ok_or_else(|| anyhow!("no address index"))?;
                        let id = store
                            .lookup(&address)?
                            .ok_or_else(|| anyhow!("address not seen in the indexed window"))?;
                        let rows = export::all_transactions(&store, id, export::EXPORT_MAX_ROWS)?;
                        let stem = format!("{}-txs", export::address_stem(&address));
                        let contents = match format {
                            ExportFormat::Csv => export::transactions_csv(&address, &rows),
                            ExportFormat::Json => export::transactions_json(&address, &rows)?,
                        };
                        (export::export_path(&stem, format), contents)
                    }
                    ExportRequest::Flows {
                        graph,
                        roots,
                        format,
                    } => {
                        let root = roots.first().map(String::as_str).unwrap_or("flows");
                        let stem = format!("{}-flows", export::address_stem(root));
                        let contents = match format {
                            ExportFormat::Csv => export::flows_csv(&graph, &labels),
                            ExportFormat::Json => export::flows_json(&graph)?,
                        };
                        (export::export_path(&stem, format), contents)
                    }
                    ExportRequest::Block(view) => (
                        export::export_path(&export::block_stem(&view.hash), ExportFormat::Json),
                        export::block_json(&view)?,
                    ),
                    ExportRequest::Query {
                        name,
                        text,
                        result,
                        format,
                    } => {
                        let contents = match format {
                            ExportFormat::Csv => export::result_csv(&result),
                            ExportFormat::Json => export::result_json(&result, &text)?,
                        };
                        (
                            export::export_path(&export::query_stem(&name), format),
                            contents,
                        )
                    }
                };
                export::write(&path, &contents)?;
                Ok(path)
            })
            .await
            .map_err(|e| anyhow!("export task: {e}"))
            .and_then(|r| r);
            match &result {
                Ok(path) => tracing::info!(path = %path.display(), "export written"),
                Err(e) => tracing::warn!("export failed: {e:#}"),
            }
            let mut app = app.write().await;
            app.address
                .export
                .finish(result.map_err(|e| format!("{e:#}")));
            app.mark_dirty();
        });
    }

    /// Answer `query` in a blocking task (the store is synchronous), reporting progress
    /// every `QUERY_PROGRESS_EVERY` and the result through `app.query`. An address
    /// result with a balance column then gets its balances from the node.
    async fn query_run(&mut self, query: Query, name: Option<String>) {
        self.stop_query().await;
        let store = self.index.clone();
        let rpc = self.rpc.clone();
        let (generation, cancel, labels, watchlist, prune_floor, not_open, features) = {
            let mut app = self.app.write().await;
            let (generation, cancel) = app.query.start(query.clone(), name);
            app.mark_dirty();
            (
                generation,
                cancel,
                app.labels.clone(),
                app.watch.lists.clone(),
                app.index_floor_ms(now_ms()),
                index_not_open(&app),
                app.index_settings,
            )
        };
        let app = self.app.clone();
        self.query_task = Some(tokio::spawn(async move {
            let result = match store {
                None => Err(anyhow!("{not_open}")),
                Some(store) => {
                    let progress_app = app.clone();
                    let run_query = query.clone();
                    tokio::task::spawn_blocking(move || {
                        let inputs = Inputs {
                            store: &store,
                            labels: &labels,
                            watchlist: &watchlist,
                            now_ms: now_ms(),
                            prune_floor_ms: prune_floor,
                            features,
                        };
                        let mut last = Instant::now();
                        let mut ctl = RunControl {
                            cancel,
                            deadline: Some(Instant::now() + QUERY_BUDGET),
                            progress: Some(Box::new(move |p| {
                                if last.elapsed() >= QUERY_PROGRESS_EVERY {
                                    last = Instant::now();
                                    let mut app = progress_app.blocking_write();
                                    app.query.progress(generation, p);
                                    app.mark_dirty();
                                }
                            })),
                        };
                        exec::run(&inputs, &run_query, &mut ctl)
                    })
                    .await
                    .map_err(|e| anyhow!("query task: {e}"))
                    .and_then(|r| r)
                }
            };
            let result = match (result, rpc) {
                (Ok(mut result), Some(rpc)) if result.balances_pending => {
                    {
                        let mut app = app.write().await;
                        app.query.fetching_balances(generation);
                        app.mark_dirty();
                    }
                    fill_balances(&rpc, &mut result).await;
                    Ok(result)
                }
                (result, _) => result,
            };
            let mut app = app.write().await;
            app.query
                .finish(generation, result.map_err(|e| format!("{e:#}")));
            app.mark_dirty();
        }));
    }

    async fn query_cancel(&mut self) {
        let mut app = self.app.write().await;
        app.query.cancel();
        app.mark_dirty();
    }

    /// Cancel the query in progress and wait for it, so the store can be closed.
    async fn stop_query(&mut self) {
        if let Some(task) = self.query_task.take() {
            self.app.write().await.query.cancel();
            let _ = task.await;
        }
    }

    /// Save the queries and show the new list. Queries another process (the CLI's
    /// `query save`) added to the file since the list was loaded are kept.
    async fn queries_set(&mut self, mut list: SavedQueries) {
        let mut app = self.app.write().await;
        if let Ok(on_disk) = SavedQueries::load() {
            for q in on_disk.queries {
                if list.get(&q.id).is_none() && app.query.saved.get(&q.id).is_none() {
                    list.upsert(q);
                }
            }
        }
        app.query.save_error = list.save().err().map(|e| {
            tracing::warn!("couldn't save the queries: {e:#}");
            format!("save queries: {e}")
        });
        app.query.saved = list;
        app.mark_dirty();
    }

    /// Apply `edit` to the watchlists file and the app's lists, and restart the
    /// subscription when the addresses it follows changed.
    async fn edit_watchlists(&mut self, edit: WatchEdit) {
        let updated =
            tokio::task::spawn_blocking(move || Watchlists::update_file(|l| l.apply(edit)))
                .await
                .unwrap_or_else(|e| Err(e.into()));
        let network = self.remote.as_ref().map(|r| r.network.clone());
        let restart = {
            let mut app = self.app.write().await;
            let restart = match updated {
                Ok(lists) => {
                    // A set: a move or a deleted list can reorder the addresses
                    // without changing which are followed.
                    let addresses = |l: &Watchlists| -> HashSet<String> {
                        let net = network.as_deref().unwrap_or_default();
                        l.addresses(net).into_iter().map(str::to_string).collect()
                    };
                    let changed = addresses(&app.watch.lists) != addresses(&lists);
                    app.watch.lists = lists;
                    // Clear only an earlier edit's error: the running task's own (a
                    // failing balance poll) still holds.
                    if changed
                        || app
                            .watch
                            .status
                            .last_error
                            .as_deref()
                            .is_some_and(|e| e.starts_with("watchlist: "))
                    {
                        app.watch.status.last_error = None;
                    }
                    changed
                }
                Err(e) => {
                    tracing::warn!("couldn't save the watchlists: {e:#}");
                    app.watch.status.last_error = Some(format!("watchlist: {e}"));
                    false
                }
            };
            app.mark_dirty();
            restart
        };
        if !restart {
            return;
        }
        self.app.write().await.watch.status.last_event_at = None;
        if let Some(h) = self.polling.watch.take() {
            h.abort();
        }
        if let (Some(rpc), Some(network)) = (self.rpc.clone(), network) {
            watch::start_watch(&rpc, &self.app, &mut self.polling, &network, true);
        }
    }

    async fn set_label(&mut self, address: String, name: Option<String>) {
        let mut app = self.app.write().await;
        let mut book = (*app.labels).clone();
        if let Err(e) = book.set_user(&address, name.as_deref()) {
            tracing::warn!("couldn't save the labels: {e:#}");
            app.watch.status.last_error = Some(format!("save labels: {e}"));
        }
        app.labels = Arc::new(book);
        app.mark_dirty();
    }

    async fn index_settings_edit(&mut self, edit: crate::config::IndexSettingsEdit) {
        // Applied to the file as it is, keeping what the CLI changed since launch. The
        // app takes only its own edit: the CLI's changes apply from the next launch, as
        // it says, so a shorter retention set there never deletes data unasked.
        // Off the controller's thread: the save waits (up to `config::LOCK_WAIT`) for a
        // lock another process may hold.
        let saved =
            tokio::task::spawn_blocking(move || crate::config::IndexSettings::update_file(&[edit]))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")));
        tracing::info!(edit = ?edit, "index settings changed");
        let mut app = self.app.write().await;
        app.index_settings.apply(edit);
        app.index_settings_error = match saved {
            Ok((_, warnings)) => {
                for (_, w) in &warnings {
                    tracing::warn!("{}: {w}", crate::config::IndexSettings::path().display());
                }
                crate::config::join_warnings(&warnings)
            }
            Err(e) => {
                tracing::warn!("couldn't save the index settings: {e:#}");
                Some(format!("save index settings: {e:#}"))
            }
        };
        app.mark_dirty();
    }

    async fn log_settings_edit(&mut self, edit: LogSettingsEdit) {
        tracing::info!(edit = ?edit, "log settings changed");
        // Applied to the file as it is, keeping what the CLI changed since launch; the
        // app takes only its own edit, as for the index settings.
        // Off the controller's thread, as the index settings' save.
        let file_edit = edit.clone();
        let saved = tokio::task::spawn_blocking(move || {
            LogSettings::update_file(std::slice::from_ref(&file_edit))
        })
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")));
        let mut app = self.app.write().await;
        app.logs.settings.apply(edit);
        let mut error = match saved {
            Ok((_, warnings)) => {
                for (_, w) in &warnings {
                    tracing::warn!("{}: {w}", LogSettings::path().display());
                }
                crate::config::join_warnings(&warnings)
            }
            Err(e) => {
                tracing::warn!("couldn't save the log settings: {e:#}");
                Some(format!("save log settings: {e:#}"))
            }
        };
        if let Some(log) = &self.log
            && let Err(e) = log.apply(&app.logs.settings)
        {
            tracing::warn!("couldn't apply the log filter: {e:#}");
            error = Some(format!("{e:#}"));
        }
        app.logs.error = error;
        app.mark_dirty();
    }

    fn log_files_refresh(&mut self) {
        let app = self.app.clone();
        self.spawn_log_task(async move {
            let listed = tokio::task::spawn_blocking(|| log_files::list(&logging::logs_dir()))
                .await
                .map_err(|e| anyhow!("{e}"))
                .and_then(|r| r.map_err(anyhow::Error::from));
            let mut app = app.write().await;
            match listed {
                Ok(files) => app.logs.files = Some(files),
                Err(e) => tracing::debug!("couldn't list the log files: {e:#}"),
            }
            app.mark_dirty();
        });
    }

    /// Index `path` in a blocking task, reporting progress, replacing the open file.
    async fn log_file_open(&mut self, path: PathBuf) {
        self.log_cancel.open.store(true, Ordering::Relaxed);
        self.log_cancel.find.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.log_cancel.open = cancel.clone();
        let generation = {
            let mut app = self.app.write().await;
            let generation = app.logs.open.as_ref().map_or(0, |o| o.generation) + 1;
            app.logs.open = Some(OpenLogFile {
                path: path.clone(),
                generation,
                ..Default::default()
            });
            app.mark_dirty();
            generation
        };
        let app = self.app.clone();
        self.spawn_log_task(async move {
            let progress_app = app.clone();
            let mut last = Instant::now();
            let opened = tokio::task::spawn_blocking(move || {
                LogFile::open(&path, &cancel, |done, total| {
                    if last.elapsed() < LOG_PROGRESS_EVERY {
                        return;
                    }
                    last = Instant::now();
                    let mut app = progress_app.blocking_write();
                    if let Some(open) = app.logs.open.as_mut().filter(|o| o.generation == generation) {
                        open.progress = done as f32 / total.max(1) as f32;
                        app.mark_dirty();
                    }
                })
            })
            .await
            .map_err(|e| anyhow!("{e}"))
            .and_then(|r| r);
            let mut app = app.write().await;
            let Some(open) = app.logs.open.as_mut().filter(|o| o.generation == generation) else {
                return;
            };
            match opened {
                Ok(file) => {
                    tracing::debug!(path = %open.path.display(), lines = file.len(), "opened log file");
                    open.file = Some(Arc::new(std::sync::RwLock::new(file)));
                    open.progress = 1.0;
                }
                Err(e) => open.error = Some(format!("{e:#}")),
            }
            app.mark_dirty();
        });
    }

    /// Index what was appended to the open file since (the Health page following it).
    fn log_file_tail(&mut self) {
        let app = self.app.clone();
        self.spawn_log_task(async move {
            // Not while a find reads the file: the write would wait for it, and the
            // GUI's reads behind the write.
            let file = {
                let app = app.read().await;
                let Some(open) = app.logs.open.as_ref() else {
                    return;
                };
                let finding = open
                    .find
                    .as_ref()
                    .is_some_and(|f| f.lines.is_none() && f.error.is_none());
                match (&open.file, finding) {
                    (Some(file), false) => file.clone(),
                    _ => return,
                }
            };
            let added = tokio::task::spawn_blocking(move || {
                file.write().expect("log file lock poisoned").refresh()
            })
            .await;
            if let Ok(Ok(added)) = added
                && added > 0
            {
                app.write().await.mark_dirty();
            }
        });
    }

    /// Find `text` in the open file (at `min` or above) in a blocking task.
    async fn log_file_find(&mut self, text: SearchText, min: Option<LogLevel>) {
        self.log_cancel.find.store(true, Ordering::Relaxed);
        let matcher = match text.matcher() {
            Ok(matcher) => matcher,
            Err(e) => {
                let mut app = self.app.write().await;
                if let Some(open) = app.logs.open.as_mut() {
                    open.find = Some(FileFind {
                        text,
                        min,
                        error: Some(e),
                        ..Default::default()
                    });
                }
                app.mark_dirty();
                return;
            }
        };
        let (file, generation) = {
            let mut app = self.app.write().await;
            let Some(open) = app.logs.open.as_mut() else {
                return;
            };
            if text.text.is_empty() {
                open.find = None;
                app.mark_dirty();
                return;
            }
            let Some(file) = open.file.clone() else {
                return;
            };
            self.log_find_generation += 1;
            let generation = self.log_find_generation;
            open.find = Some(FileFind {
                text,
                min,
                generation,
                ..Default::default()
            });
            app.mark_dirty();
            (file, generation)
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.log_cancel.find = cancel.clone();
        let app = self.app.clone();
        self.spawn_log_task(async move {
            let progress_app = app.clone();
            let mut last = Instant::now();
            let found = tokio::task::spawn_blocking(move || {
                let file = file.read().expect("log file lock poisoned");
                file.find(&matcher, min, &cancel, |done, total| {
                    if last.elapsed() < LOG_PROGRESS_EVERY {
                        return;
                    }
                    last = Instant::now();
                    let mut app = progress_app.blocking_write();
                    if let Some(find) = current_find(&mut app, generation) {
                        find.progress = done as f32 / total.max(1) as f32;
                        app.mark_dirty();
                    }
                })
            })
            .await
            .map_err(|e| anyhow!("{e}"))
            .and_then(|r| r);
            let mut app = app.write().await;
            if let Some(find) = current_find(&mut app, generation) {
                match found {
                    Ok(lines) => {
                        find.lines = Some(Arc::new(lines));
                        find.progress = 1.0;
                    }
                    Err(e) => find.error = Some(format!("{e:#}")),
                }
                app.mark_dirty();
            }
        });
    }

    /// Search `files` for `text` (at `min` or above) in a blocking task.
    async fn log_search(&mut self, files: Vec<PathBuf>, text: SearchText, min: Option<LogLevel>) {
        self.log_cancel.search.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.log_cancel.search = cancel.clone();
        let (generation, infos) = {
            let mut app = self.app.write().await;
            let generation = app.logs.search.generation + 1;
            let error = text.matcher().err();
            app.logs.search = LogSearch {
                running: error.is_none(),
                error,
                generation,
                ..Default::default()
            };
            app.mark_dirty();
            if !app.logs.search.running {
                return;
            }
            let infos: Vec<LogFileInfo> = app
                .logs
                .files
                .iter()
                .flatten()
                .filter(|f| files.contains(&f.path))
                .cloned()
                .collect();
            (generation, infos)
        };
        let Ok(matcher) = text.matcher() else {
            return;
        };
        tracing::debug!(files = infos.len(), "searching the log files");
        let app = self.app.clone();
        self.spawn_log_task(async move {
            let progress_app = app.clone();
            let mut last = Instant::now();
            let result = tokio::task::spawn_blocking(move || {
                log_files::search(
                    &infos,
                    &matcher,
                    min,
                    LOG_SEARCH_MAX_HITS,
                    &cancel,
                    |done, total| {
                        if last.elapsed() < LOG_PROGRESS_EVERY {
                            return;
                        }
                        last = Instant::now();
                        let mut app = progress_app.blocking_write();
                        if app.logs.search.generation == generation {
                            app.logs.search.progress = done as f32 / total.max(1) as f32;
                            app.mark_dirty();
                        }
                    },
                )
            })
            .await
            .map_err(|e| anyhow!("{e}"))
            .and_then(|r| r);
            let mut app = app.write().await;
            let search = &mut app.logs.search;
            if search.generation != generation {
                return;
            }
            search.running = false;
            match result {
                Ok(result) => {
                    search.progress = 1.0;
                    search.result = Some(result);
                }
                Err(e) => search.error = Some(format!("{e:#}")),
            }
            app.mark_dirty();
        });
    }

    /// Track a Health page task, first dropping those that finished: following a file and
    /// listing the files add one every few seconds while the page is open.
    fn spawn_log_task(&mut self, task: impl Future<Output = ()> + Send + 'static) {
        while self.log_tasks.try_join_next().is_some() {}
        self.log_tasks.spawn(task);
    }

    /// Cancel the Health page's file work and wait for it.
    async fn stop_log_tasks(&mut self) {
        for flag in [
            &self.log_cancel.open,
            &self.log_cancel.find,
            &self.log_cancel.search,
        ] {
            flag.store(true, Ordering::Relaxed);
        }
        while self.log_tasks.join_next().await.is_some() {}
    }

    fn refresh_labels(&mut self) {
        let app = self.app.clone();
        self.polling.spawn_request(async move {
            labels::refresh_kaspa_org(&app).await;
        });
    }
}

/// How often a log file task reports its progress.
const LOG_PROGRESS_EVERY: Duration = Duration::from_millis(100);
/// The most hits a search across log files keeps.
const LOG_SEARCH_MAX_HITS: usize = 10_000;

/// The cancel flags of the Health page's file work.
#[derive(Default)]
struct LogCancel {
    open: Arc<AtomicBool>,
    find: Arc<AtomicBool>,
    search: Arc<AtomicBool>,
}

/// The open file's find, if it is still the one numbered `generation`.
fn current_find(app: &mut App, generation: u64) -> Option<&mut FileFind> {
    app.logs
        .open
        .as_mut()?
        .find
        .as_mut()
        .filter(|f| f.generation == generation)
}

/// Why a query can't run on `app`: the index isn't open (yet), and the reason.
fn index_not_open(app: &App) -> String {
    use crate::app::ChainPhase;
    if !app.connection.is_direct() {
        return "Queries read the address index, which needs a direct node connection (a URL), not the resolver".to_string();
    }
    match &app.chain.phase {
        ChainPhase::Error(e) => format!("The address index isn't open: {e}"),
        ChainPhase::Idle => "The address index isn't open yet: connecting".to_string(),
        ChainPhase::Opening => {
            "The address index is still opening; try again in a moment".to_string()
        }
        _ => "The address index isn't open yet".to_string(),
    }
}

/// Fill an address result's balance column from the node, for the first
/// `QUERY_BALANCES_MAX` rows (best effort: a failed call leaves them unknown).
async fn fill_balances(rpc: &RpcManager, result: &mut exec::ResultSet) {
    result.balances_pending = false;
    if result.entity != Entity::Addresses {
        return;
    }
    let (Some(address_col), Some(balance_col)) = (
        result
            .columns
            .iter()
            .position(|c| c.source == ColumnSource::Field(FieldId::AddrAddress)),
        result
            .columns
            .iter()
            .position(|c| c.source == ColumnSource::Field(FieldId::AddrBalance)),
    ) else {
        return;
    };
    let addresses: Vec<kaspa_rpc_core::RpcAddress> = result
        .rows
        .iter()
        .take(QUERY_BALANCES_MAX)
        .filter_map(|row| match &row[address_col] {
            Cell::Address(a) => kaspa_rpc_core::RpcAddress::try_from(a.as_str()).ok(),
            _ => None,
        })
        .collect();
    if addresses.is_empty() {
        return;
    }
    let Ok(balances) = rpc.balances(addresses).await else {
        return;
    };
    let by_address: std::collections::HashMap<String, u64> = balances.into_iter().collect();
    for row in &mut result.rows {
        if let Cell::Address(a) = &row[address_col]
            && let Some(balance) = by_address.get(a)
        {
            row[balance_col] = Cell::Amount(*balance as i64);
        }
    }
}

/// Everything the address info pane and the Explorer's address page show: the
/// node's balance, and from the index (in a blocking task, the store is synchronous)
/// the profile, first page of transactions, counterparties, balance curve and cluster.
/// Without an index (the resolver) only the balance, with a note saying why.
async fn address_view(
    rpc: Arc<RpcManager>,
    store: Option<Arc<IndexStore>>,
    labels: Arc<LabelBook>,
    address: String,
) -> Result<AddressView> {
    let balance = match kaspa_rpc_core::RpcAddress::try_from(address.as_str()) {
        Ok(parsed) => rpc.balance(parsed).await.ok(),
        Err(e) => return Err(anyhow!("invalid address: {e}")),
    };
    let Some(store) = store else {
        return Ok(AddressView {
            profile: AddressProfile::unindexed(&address),
            balance,
            page: query::Page {
                items: Vec::new(),
                next: None,
            },
            peers: Vec::new(),
            curve: Vec::new(),
            cluster: None,
            index_note: Some(
                "Transactions and totals need the address index, which runs with a direct \
                 node connection (a URL), not the resolver."
                    .to_string(),
            ),
        });
    };
    tokio::task::spawn_blocking(move || -> Result<AddressView> {
        let profile = query::profile(&store, &address)?;
        let (page, peers, curve, cluster) = match profile.id {
            Some(id) => {
                let deltas = query::balance_deltas(&store, id, 0)?;
                (
                    query::transactions(&store, id, None, ADDRESS_PAGE)?,
                    query::counterparties(&store, id, ADDRESS_PEERS)?,
                    query::balance_curve(&deltas, balance),
                    Some(query::cluster(&store, &labels, id, CLUSTER_MEMBERS)?),
                )
            }
            None => (
                query::Page {
                    items: Vec::new(),
                    next: None,
                },
                Vec::new(),
                Vec::new(),
                None,
            ),
        };
        Ok(AddressView {
            profile,
            balance,
            page,
            peers,
            curve,
            cluster,
            index_note: None,
        })
    })
    .await
    .map_err(|e| anyhow!("address lookup task: {e}"))?
}

/// A block page: `get_block` and `get_block_reward_info` from the node, then the
/// index's acceptance data for its transactions.
async fn block_view(
    rpc: Arc<RpcManager>,
    store: Option<Arc<IndexStore>>,
    hash: String,
) -> Result<BlockView> {
    let hash = parse_hash(&hash)?;
    let (block, reward) = tokio::join!(rpc.block(hash), rpc.block_reward(hash));
    let mut view = BlockView::from_rpc(&block?);
    // Older nodes don't answer; the page just lacks the row.
    view.reward = reward.ok().map(Into::into);
    let Some(store) = store else {
        return Ok(view);
    };
    tokio::task::spawn_blocking(move || {
        explorer::enrich_block(&store, &mut view)?;
        Ok(view)
    })
    .await
    .map_err(|e| anyhow!("block enrich task: {e}"))?
}

/// A transaction page: from the index if it was accepted in the indexed window, else
/// from the mempool, else from `block_hint` (a block it is known to be in). Inputs of
/// a node transaction are resolved from the index where possible.
async fn tx_view(
    rpc: Arc<RpcManager>,
    store: Option<Arc<IndexStore>>,
    txid: String,
    block_hint: Option<String>,
) -> Result<TxView> {
    let id = parse_hex(&txid).ok_or_else(|| anyhow!("a transaction id is 64 hex characters"))?;
    if let Some(store) = store.clone() {
        let found = tokio::task::spawn_blocking(move || query::transaction(&store, &id))
            .await
            .map_err(|e| anyhow!("transaction lookup task: {e}"))??;
        if let Some(detail) = found {
            return Ok(TxView::from_index(detail));
        }
    }
    let rpc_id = parse_hash(&txid)?;
    let from_node = match rpc.mempool_entry(rpc_id).await {
        Ok(entry) => Some(TxView::from_mempool(&entry)),
        Err(_) => match block_hint {
            Some(block) => {
                let block = rpc.block(parse_hash(&block)?).await?;
                TxView::from_block(&block, &txid)
            }
            None => None,
        },
    };
    let Some(view) = from_node else {
        return Err(anyhow!(match store {
            Some(_) => {
                "Not in the mempool and not accepted within the indexed window. \
                 Open it from its block's page if you know the block."
            }
            None => {
                "Not in the mempool. Accepted transactions need the address index, which \
                 runs with a direct node connection (a URL), not the resolver."
            }
        }));
    };
    let Some(store) = store else {
        return Ok(view);
    };
    let mut view = view;
    tokio::task::spawn_blocking(move || {
        explorer::enrich_tx(&store, &mut view)?;
        Ok(view)
    })
    .await
    .map_err(|e| anyhow!("transaction enrich task: {e}"))?
}

/// An error as a JSON object, for views that show JSON responses.
fn error_json(e: &anyhow::Error) -> String {
    serde_json::to_string_pretty(&serde_json::json!({ "error": e.to_string() })).unwrap_or_default()
}
