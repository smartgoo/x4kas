//! egui/eframe desktop frontend.

mod actions;
mod address;
mod analytics;
mod blockdag;
mod connection;
mod dashboard;
mod dialogs;
mod explorer;
mod flows;
mod health_charts;
mod help;
mod log_table;
mod log_view;
mod logs_page;
mod mempool;
mod monitoring;
mod pane;
mod query;
mod rpc_explorer;
mod sankey;
mod settings;
mod terminal;
mod theme;
mod toasts;
mod wallet;
mod widgets;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui::{self, Event, Key, Modifiers, RichText, Stroke, ViewportCommand};
use tokio::sync::{RwLock, oneshot};

use crate::Args;
use connection::ConnectionWindow;
use explorer::ExplorerUi;
use flows::FlowWindowUi;
use logs_page::LogsPage;
use monitoring::MonitoringTab;
use pane::InfoPane;
use query::QueryTab;
use sankey::SankeyWindowUi;
use settings::SettingsPage;
use terminal::TerminalPane;
use toasts::Toasts;
use wallet::WalletTab;
use widgets::kv;
use x4kas_core::app::{
    ActiveConnection, App, ChainPhase, ConnectionStatus, HealthIssue, Severity, StartPoint, Tab,
};
use x4kas_core::chain_stream;
use x4kas_core::chain_stream::StreamStart;
use x4kas_core::config::{ConnectionKind, ConnectionSettings};
use x4kas_core::controller::{self, CommandSender, ControllerArgs, RemoteTarget, UiCommand};
use x4kas_core::format::{format_duration, format_duration_ms, format_number, format_utc, now_ms};
use x4kas_core::labels;
use x4kas_core::logging::{LogBuffer, Unseen};
use x4kas_core::rpc::market;

/// How the GUI ended.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Quit,
    /// The user reset the app from Settings: delete its data and launch it again.
    Reset,
}

/// Start background tasks on `rt` and run the GUI on the current (main) thread.
pub fn run(
    rt: &tokio::runtime::Runtime,
    args: Args,
    logs: Option<&x4kas_core::logging::LogRuntime>,
) -> Result<Exit> {
    let app = Arc::new(RwLock::new(App::default()));

    // `--url` overrides the saved connection choice; without it, open the connection
    // window so the user can pick one.
    let mut settings = ConnectionSettings::load().unwrap_or_else(|e| {
        tracing::warn!("couldn't load the connection settings: {e:#}");
        ConnectionSettings::default()
    });
    let remote = args.url.clone().map(|url| {
        settings.switch_network(&args.network);
        settings.kind = ConnectionKind::Url;
        settings.url = url.clone();
        RemoteTarget {
            url: Some(url),
            network: args.network.clone(),
        }
    });
    let connection = ConnectionWindow::new(settings, remote.is_none());

    // Background tasks use `tokio::spawn`, so spawn them inside the runtime context.
    // The guard is dropped before the GUI starts: blocking lock calls from the main
    // thread panic inside a runtime context.
    let cmd_tx = {
        let _guard = rt.enter();
        market::start_market_polling(app.clone(), Duration::from_secs(60));
        labels::start_label_refresh(app.clone());
        let sampler = x4kas_core::metrics::start_sampler(app.clone());
        controller::spawn(
            rt.handle(),
            app.clone(),
            ControllerArgs {
                remote,
                refresh_interval_ms: args.refresh_interval_ms,
                backfill: Some(StreamStart::default_backfill()),
                log: logs.map(|l| l.control()),
                app_tasks: vec![sampler],
            },
        )
    };

    // The latest log records, for the Health page.
    let log_buffer = logs.and_then(|l| l.buffer());

    let options = eframe::NativeOptions {
        // Window geometry and egui's own memory (panel sizes) persist here, next to the
        // app's other files, with the preferences `GuiApp::save` keeps.
        persistence_path: Some(x4kas_core::config::data_dir().join("gui.ron")),
        viewport: egui::ViewportBuilder::default()
            .with_title("x4kas")
            // The dock/taskbar icon (egui's logo otherwise).
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon.png"))
                    .expect("the bundled icon is a valid PNG"),
            )
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([1200.0, 750.0])
            // macOS: hide the title bar and draw under it, so the window buttons sit on
            // the top bar. No effect on other platforms.
            .with_fullsize_content_view(true)
            .with_titlebar_shown(false)
            .with_title_shown(false)
            // macOS: a window with a background draws its frame's light highlight line
            // along the top edge, over our top bar. Transparent windows don't; the
            // content stays opaque (`GuiApp::clear_color`).
            .with_transparent(true),
        ..Default::default()
    };

    let reset = Arc::new(AtomicBool::new(false));
    let reset_report = args.reset_report.clone();
    let gui_reset = reset.clone();
    eframe::run_native(
        "x4kas",
        options,
        Box::new(move |cc| {
            theme::apply(&cc.egui_ctx);
            let ctx = cc.egui_ctx.clone();
            app.blocking_write().repaint = Some(Arc::new(move || ctx.request_repaint()));
            let mut gui = GuiApp::new(app, cmd_tx, connection, gui_reset, cc.storage);
            gui.logs = LogsPage::new(log_buffer.clone());
            gui.log_buffer = log_buffer;
            if let Some(report) = reset_report {
                gui.settings.show_reset_report(report);
                gui.page = Some(Page::Settings);
            }
            Ok(Box::new(gui))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI error: {e}"))?;
    Ok(if reset.load(Ordering::SeqCst) {
        Exit::Reset
    } else {
        Exit::Quit
    })
}

/// What this frame's Esc closes: one thing, the topmost. Windows first (in the order
/// they draw, so the one on top), then the info pane, then Settings.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EscTarget {
    Help,
    Connection,
    Dialog,
    Sankey,
    Flows,
    /// The Query tab's save dialog.
    QueryDialog,
    /// A Wallet tab dialog (open, create, send…).
    WalletDialog,
    /// The Settings page's reset confirmation.
    SettingsDialog,
    Pane,
    /// Settings or Logs.
    Page,
}

/// How long the shutdown waits before offering to quit without finishing.
const SHUTDOWN_PATIENCE: Duration = Duration::from_secs(5);
/// How long a quit by the system (macOS's Quit) waits for the shutdown before the
/// process ends regardless: the window may already be gone, so there is no one to ask.
const QUIT_PATIENCE: Duration = Duration::from_secs(10);

/// What the GUI remembers between launches, beyond what eframe keeps by itself (the
/// window's size and position, panel sizes). Saved through `eframe::App::save`.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Prefs {
    active_tab: Tab,
    /// The analytics cards' time windows, by `AnalyticsPanel` (a list, so a saved
    /// shorter one from before a panel was added still loads).
    windows: Option<Vec<x4kas_core::app::TimeWindow>>,
    /// The Explorer's recently viewed pane is open (it is until closed).
    #[serde(default = "yes")]
    recents_open: bool,
    /// The flow graph writes the amount over every edge.
    #[serde(default)]
    flow_amounts: bool,
    /// The Query tab's saved queries pane is open.
    #[serde(default = "yes")]
    query_sidebar_open: bool,
    /// The watchlist the Monitoring tab shows, and the one its Activity filter picks.
    #[serde(default)]
    watchlist: Option<x4kas_core::watch::ListId>,
    #[serde(default)]
    activity_list: Option<x4kas_core::watch::ListId>,
}

fn yes() -> bool {
    true
}

const PREFS_KEY: &str = "prefs";

/// A page drawn in place of the active tab, opened from the top bar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Settings,
    Logs,
}

struct GuiApp {
    app: Arc<RwLock<App>>,
    cmd_tx: CommandSender,
    /// Set once a close was requested; resolves when the controller has shut down.
    shutdown_rx: Option<oneshot::Receiver<()>>,
    shutdown_since: Option<Instant>,
    shutdown_complete: bool,
    /// The close under way is a reset (Settings): `run` reports `Exit::Reset`.
    reset: Arc<AtomicBool>,
    /// A text field had focus or a popup (a menu) was open at the end of the last
    /// frame: egui gives this frame's Esc to them (it clears the focus before the frame
    /// runs, so this is the only way to know), and nothing else should take it.
    esc_taken: bool,
    show_help: bool,
    connection: ConnectionWindow,
    terminal: TerminalPane,
    monitoring: MonitoringTab,
    explorer: ExplorerUi,
    /// The page shown in place of the active tab, if any.
    page: Option<Page>,
    settings: SettingsPage,
    logs: LogsPage,
    /// The latest log records (the Health page's Live view, the health icon's count).
    log_buffer: Option<Arc<LogBuffer>>,
    pane: InfoPane,
    flow_window: FlowWindowUi,
    sankey_window: SankeyWindowUi,
    dialogs: dialogs::Dialogs,
    toasts: Toasts,
    query: QueryTab,
    wallet: WalletTab,
}

impl GuiApp {
    fn new(
        app: Arc<RwLock<App>>,
        cmd_tx: CommandSender,
        connection: ConnectionWindow,
        reset: Arc<AtomicBool>,
        storage: Option<&dyn eframe::Storage>,
    ) -> Self {
        let mut explorer = ExplorerUi::default();
        let mut flow_window = FlowWindowUi::default();
        let mut query = QueryTab::default();
        let mut monitoring = MonitoringTab::default();
        if let Some(prefs) = storage.and_then(|s| eframe::get_value::<Prefs>(s, PREFS_KEY)) {
            let mut state = app.blocking_write();
            state.active_tab = prefs.active_tab;
            if let Some(windows) = prefs.windows {
                for (slot, window) in state.analytics.windows.iter_mut().zip(windows) {
                    *slot = window;
                }
            }
            explorer.recents_open = prefs.recents_open;
            flow_window.show_amounts = prefs.flow_amounts;
            query.sidebar_open = prefs.query_sidebar_open;
            monitoring.selected = prefs.watchlist;
            monitoring.activity_filter = prefs.activity_list;
        }
        Self {
            app,
            cmd_tx,
            shutdown_rx: None,
            shutdown_since: None,
            shutdown_complete: false,
            reset,
            esc_taken: false,
            show_help: false,
            connection,
            terminal: TerminalPane::new(),
            monitoring,
            explorer,
            page: None,
            settings: SettingsPage::default(),
            logs: LogsPage::default(),
            log_buffer: None,
            pane: InfoPane::default(),
            flow_window,
            sankey_window: SankeyWindowUi::default(),
            dialogs: dialogs::Dialogs::default(),
            toasts: Toasts::default(),
            query,
            wallet: WalletTab::default(),
        }
    }

    /// Defer window close until the controller has disconnected and saved state.
    /// Ctrl+Q off macOS asks for the same close, so it takes the same path. On macOS the
    /// app menu takes Cmd+Q before egui sees it: that quit ends in `on_exit`.
    fn handle_close(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Q)) {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.shutdown_complete {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            if self.shutdown_rx.is_none() {
                tracing::info!("window close requested: shutting down");
                let (tx, rx) = oneshot::channel();
                let _ = self.cmd_tx.send(UiCommand::Shutdown(tx));
                self.shutdown_rx = Some(rx);
                self.shutdown_since = Some(Instant::now());
            }
        }

        // A reset from Settings closes the app the same way; `main` wipes its data and
        // relaunches it once the window is gone.
        if std::mem::take(&mut self.settings.reset_requested) && !self.is_shutting_down() {
            tracing::info!("reset requested: closing to wipe the data directory");
            self.reset.store(true, Ordering::SeqCst);
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }

        if let Some(rx) = &mut self.shutdown_rx {
            match rx.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                // Done, or the controller is gone — either way it's safe to close.
                _ => {
                    self.shutdown_rx = None;
                    self.shutdown_complete = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    /// A window (Help, Connection, a dialog, the transaction flow, the flow graph) is
    /// on show.
    fn modal_open(&self, app: &App) -> bool {
        self.show_help
            || self.connection.open
            || self.dialogs.any_open()
            || app.sankey.open
            || app.address.flows.open
            || self.tab_modal(app, Tab::Query)
            || self.settings.modal_open()
            || self.tab_modal(app, Tab::Wallet)
    }

    /// Whether `tab`'s own dialog (the Query tab's save dialog, a Wallet tab dialog) is
    /// on show: only while that tab is drawn. One left open on a tab that isn't (another
    /// tab or a page is up) isn't on screen, and must not take Esc and the shortcuts.
    fn tab_modal(&self, app: &App, tab: Tab) -> bool {
        self.page.is_none()
            && app.active_tab == tab
            && match tab {
                Tab::Query => self.query.modal_open(),
                Tab::Wallet => self.wallet.modal_open(),
                _ => false,
            }
    }

    /// What this frame's Esc closes, if anything.
    fn esc_target(&self, ctx: &egui::Context, app: &App) -> Option<EscTarget> {
        if self.esc_taken || !ctx.input(|i| i.key_pressed(Key::Escape)) {
            return None;
        }
        if self.show_help {
            Some(EscTarget::Help)
        } else if self.connection.open {
            Some(EscTarget::Connection)
        } else if self.dialogs.any_open() {
            Some(EscTarget::Dialog)
        } else if app.sankey.open {
            Some(EscTarget::Sankey)
        } else if app.address.flows.open {
            Some(EscTarget::Flows)
        } else if self.tab_modal(app, Tab::Query) {
            Some(EscTarget::QueryDialog)
        } else if self.tab_modal(app, Tab::Wallet) {
            Some(EscTarget::WalletDialog)
        } else if self.page == Some(Page::Settings) && self.settings.modal_open() {
            Some(EscTarget::SettingsDialog)
        } else if app.explorer.pane.is_some() {
            Some(EscTarget::Pane)
        } else if self.page.is_some() {
            Some(EscTarget::Page)
        } else {
            None
        }
    }

    fn is_shutting_down(&self) -> bool {
        self.shutdown_rx.is_some() || self.shutdown_complete
    }
}

impl eframe::App for GuiApp {
    /// Opaque: the window is transparent only to lose macOS's frame highlight.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::BG.to_normalized_gamma_f32()
    }

    /// The last call before the app ends, after `save`. Our own close (the window's
    /// close button, Cmd+Q off macOS, a reset) has finished its shutdown by then. macOS's
    /// Quit (Cmd+Q, which the app menu takes before egui sees it, the menu, the Dock,
    /// logging out) comes straight here instead, and the process exits as soon as this
    /// returns (`main` never gets control back): so shut down here, waiting at most
    /// `QUIT_PATIENCE`, and write out the log file's last lines.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.shutdown_complete {
            return;
        }
        tracing::info!("quit by the system (app menu, Dock or Cmd+Q): shutting down");
        let started = Instant::now();
        let mut rx = self.shutdown_rx.take().unwrap_or_else(|| {
            let (tx, rx) = oneshot::channel();
            let _ = self.cmd_tx.send(UiCommand::Shutdown(tx));
            rx
        });
        // The main thread, outside the runtime: poll rather than block on it.
        loop {
            match rx.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) if started.elapsed() < QUIT_PATIENCE => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(oneshot::error::TryRecvError::Empty) => {
                    tracing::warn!(
                        "the shutdown didn't finish within {}s: exiting anyway",
                        QUIT_PATIENCE.as_secs()
                    );
                    break;
                }
                // Done, or the controller is gone.
                _ => break,
            }
        }
        x4kas_core::logging::flush();
    }

    /// Called by eframe every `auto_save_interval` and on exit.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        // `try_write`: the frame loop holds the lock while drawing, but `save` runs
        // between frames on the same thread, so this only fails if a background task
        // has it; then this save is skipped and the next one catches up.
        let Ok(app) = self.app.try_write() else {
            return;
        };
        let prefs = Prefs {
            active_tab: app.active_tab,
            windows: Some(app.analytics.windows.to_vec()),
            recents_open: self.explorer.recents_open,
            flow_amounts: self.flow_window.show_amounts,
            query_sidebar_open: self.query.sidebar_open,
            watchlist: self.monitoring.selected,
            activity_list: self.monitoring.activity_filter,
        };
        eframe::set_value(storage, PREFS_KEY, &prefs);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let started = std::time::Instant::now();
        self.frame(ctx);
        // Charted on the Health page's Live view (waiting for the app's lock included:
        // the window stalls through it all the same).
        self.logs.record_frame(started.elapsed());
    }
}

impl GuiApp {
    /// Draw one frame.
    fn frame(&mut self, ctx: &egui::Context) {
        self.handle_close(ctx);

        let app_state = self.app.clone();
        let mut app = app_state.blocking_write();

        let modal_open = self.modal_open(&app);
        handle_shortcuts(
            ctx,
            &mut app,
            &mut self.show_help,
            &mut self.page,
            &mut self.terminal,
            &mut self.explorer,
            modal_open,
        );
        let testnet = app
            .node
            .server_info
            .as_ref()
            .is_some_and(|s| s.network_id.contains("testnet"));
        widgets::set_testnet(ctx, testnet);
        widgets::set_direct(ctx, app.connection.is_direct());
        widgets::set_labels(ctx, app.labels.clone());
        self.wallet.auto_lock(ctx, &mut app);

        // The Health page on show is someone looking: nothing logged so far is new.
        let unseen = match &self.log_buffer {
            Some(buffer) if self.page == Some(Page::Logs) => {
                buffer.mark_seen();
                Unseen::default()
            }
            Some(buffer) => buffer.unseen(),
            None => Unseen::default(),
        };
        egui::TopBottomPanel::top("top_bar")
            .frame(bar_frame())
            .exact_height(TITLE_BAR_HEIGHT)
            .show(ctx, |ui| {
                top_bar(
                    ui,
                    &mut app,
                    &mut self.show_help,
                    &mut self.page,
                    &mut self.terminal,
                    &unseen,
                )
            });
        // Added before the terminal so it stays at the very bottom, below it.
        egui::TopBottomPanel::bottom("status_bar")
            .frame(bar_frame())
            .show(ctx, |ui| {
                status_bar(ui, &mut app, &mut self.connection, &self.cmd_tx)
            });
        self.terminal.show(ctx);
        if self.terminal.has_focus() {
            // Esc belongs to the shell (vim etc.), not the popups drawn below.
            ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        }
        // One thing closes per Esc: the topmost window, else the pane, else Settings.
        let esc = self.esc_target(ctx, &app);
        if esc == Some(EscTarget::Pane) {
            app.explorer.close_pane();
        } else if esc == Some(EscTarget::Page) {
            self.page = None;
        }
        // The info pane slides in over the right of the tab, between the bars and above
        // the terminal, without moving what is behind it.
        self.pane.show(ctx, &mut app, &self.cmd_tx);

        egui::CentralPanel::default().show(ctx, |ui| {
            match self.page {
                Some(Page::Settings) => {
                    self.settings.show(
                        ui,
                        &mut app,
                        &self.cmd_tx,
                        esc == Some(EscTarget::SettingsDialog),
                    );
                    return;
                }
                Some(Page::Logs) => {
                    self.logs.show(ui, &mut app, &self.cmd_tx);
                    return;
                }
                None => {}
            }
            match app.active_tab {
                Tab::Dashboard => dashboard::show(ui, &mut app),
                Tab::Explorer => self.explorer.show(ui, &mut app, &self.cmd_tx),
                Tab::Query => self.query.show(
                    ui,
                    &mut app,
                    &self.cmd_tx,
                    esc == Some(EscTarget::QueryDialog),
                    modal_open,
                ),
                Tab::Monitoring => self.monitoring.show(ui, &mut app, &self.cmd_tx),
                Tab::Mempool => mempool::show(ui, &app),
                Tab::RpcExplorer => rpc_explorer::show(ui, &mut app, &self.cmd_tx),
                Tab::Wallet => self.wallet.show(
                    ui,
                    &mut app,
                    &self.cmd_tx,
                    esc == Some(EscTarget::WalletDialog),
                ),
            }
        });
        // Label edits from any address widget (chip, right-click menu, Settings).
        for (address, name) in widgets::take_label_requests(ctx) {
            let _ = self.cmd_tx.send(UiCommand::SetLabel { address, name });
        }

        // "Open in Explorer" from anywhere (a right-click menu, the info pane, a
        // Cmd+click): switch to the tab, close the pane, and show the page: from outside
        // the Explorer in its own sub tab (a new one, or the one already on that page);
        // a click inside it navigates the active one.
        let requests = widgets::take_explorer_requests(ctx);
        if !requests.is_empty() {
            app.active_tab = Tab::Explorer;
            self.page = None;
            app.explorer.close_pane();
        }
        for (page, new_tab) in requests {
            if new_tab {
                app.explorer.show_in_tab(page);
            } else {
                app.explorer.navigate(page);
            }
        }

        // A click on any address, block hash (or a block in the DAG visualizer) or
        // transaction id outside the Explorer shows it in the info pane, whatever the
        // tab; the pane draws it next frame.
        if let Some(page) = widgets::take_pane_request(ctx) {
            app.explorer.open_pane(page);
            ctx.request_repaint();
        }
        // "Query …" from an address's or a block's menu: the Query tab loads and runs it.
        if let Some((query, id)) = widgets::take_query_request(ctx) {
            app.query.preload = Some(query);
            app.query.preload_id = id;
            app.active_tab = Tab::Query;
            self.page = None;
            app.explorer.close_pane();
            ctx.request_repaint();
        }
        self.flow_window
            .show(ctx, &mut app, &self.cmd_tx, esc == Some(EscTarget::Flows));
        // The transaction flow, opened from a transaction page (also over the flow graph).
        self.sankey_window
            .show(ctx, &mut app, &self.cmd_tx, esc == Some(EscTarget::Sankey));
        // The label and watchlist dialogs, asked for by the action bar; above the flow
        // window, which can be open underneath.
        let target = self.monitoring.target_list(&app);
        self.dialogs.take_requests(ctx, &app, target);
        self.dialogs
            .show(ctx, &app, &self.cmd_tx, esc == Some(EscTarget::Dialog));
        // Watchlist alerts pop up over any tab.
        self.toasts.collect(&app);
        self.toasts.show(ctx, &app);

        self.connection.show(
            ctx,
            &mut app,
            &self.cmd_tx,
            esc == Some(EscTarget::Connection),
        );
        help::show(ctx, &mut self.show_help, esc == Some(EscTarget::Help));

        if self.is_shutting_down() {
            let waited = self.shutdown_since.map_or(Duration::ZERO, |t| t.elapsed());
            egui::Modal::new(egui::Id::new("shutdown_modal")).show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(if self.reset.load(Ordering::SeqCst) {
                        "Resetting: shutting down…"
                    } else {
                        "Shutting down…"
                    });
                });
                // The controller is finishing the index writer's last batch and
                // disconnecting; if that takes too long, let the user leave anyway.
                if waited > SHUTDOWN_PATIENCE {
                    let resetting = self.reset.load(Ordering::SeqCst);
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(if resetting {
                            "Still finishing the last index batch and disconnecting. Quitting \
                             now cancels the reset."
                        } else {
                            "Still finishing the last index batch and disconnecting."
                        })
                        .weak(),
                    );
                    if ui
                        .button("Quit now")
                        .on_hover_text(if resetting {
                            "Close without waiting and without resetting: the index may \
                             still be in use"
                        } else {
                            "Close without waiting; the index is written in atomic batches"
                        })
                        .clicked()
                    {
                        // The writer may still have the index open: deleting it under
                        // the writer isn't a reset, so quitting now cancels it.
                        tracing::warn!(
                            waited_s = self.shutdown_since.map(|t| t.elapsed().as_secs()),
                            resetting,
                            "quit before the shutdown finished"
                        );
                        self.reset.store(false, Ordering::SeqCst);
                        self.shutdown_rx = None;
                        self.shutdown_complete = true;
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                }
            });
        }
        // The page went away under its reset confirmation (a tab, the ⚙ button).
        if self.page != Some(Page::Settings) {
            self.settings.cancel_reset();
        }
        // For the next frame's Esc (see `esc_taken`).
        self.esc_taken = ctx.memory(|m| m.focused().is_some()) || egui::Popup::is_any_open(ctx);

        // Keep time-based values (seconds behind the tip, "ago" times) ticking. Wake on the
        // next whole second rather than 1s from now, so they tick evenly even when
        // data updates trigger frames at arbitrary times.
        let to_next_second = 1.0 - ctx.input(|i| i.time).fract();
        ctx.request_repaint_after(Duration::from_secs_f64(to_next_second));
    }
}

/// `modal_open`: a window is on show, so the page behind it keeps its keys (the tab
/// numbers, pause) to itself; only the terminal toggle and the help toggle still work.
fn handle_shortcuts(
    ctx: &egui::Context,
    app: &mut App,
    show_help: &mut bool,
    page: &mut Option<Page>,
    terminal: &mut TerminalPane,
    explorer: &mut ExplorerUi,
    modal_open: bool,
) {
    const TAB_KEYS: [Key; 7] = [
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
        Key::Num7,
    ];

    // Works even while the terminal or a text field has focus.
    if ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::Backtick)) {
        terminal.toggle();
    }
    if terminal.has_focus() {
        return;
    }
    if !ctx.wants_keyboard_input() {
        let question = ctx.input_mut(|i| take_text_event(i, "?"));
        if question || ctx.input(|i| i.key_pressed(Key::F1)) {
            *show_help = !*show_help;
        }
    }
    if modal_open {
        return;
    }
    history_navigation(ctx, app);
    // Modifier combinations type nothing, so they work from the search field too.
    if app.active_tab == Tab::Explorer && page.is_none() {
        explorer.handle_shortcuts(ctx, app);
    }
    if ctx.wants_keyboard_input() {
        return;
    }

    ctx.input(|i| {
        for (key, tab) in TAB_KEYS.iter().zip(Tab::all()) {
            if i.key_pressed(*key) {
                app.active_tab = *tab;
                *page = None;
            }
        }
        if i.modifiers.ctrl && i.key_pressed(Key::Tab) {
            if i.modifiers.shift {
                app.prev_tab();
            } else {
                app.next_tab();
            }
            *page = None;
        }
        if i.key_pressed(Key::P) {
            app.paused = !app.paused;
        }
    });
}

/// Back and forward through the history, like a browser: Cmd+[ / Cmd+] (Alt+Left /
/// Alt+Right too) and the mouse's back and forward buttons. The info pane's history
/// when it is open, else the Explorer tab's.
fn history_navigation(ctx: &egui::Context, app: &mut App) {
    let (back, forward) = ctx.input_mut(|i| {
        let back = i.consume_key(Modifiers::COMMAND, Key::OpenBracket)
            || i.consume_key(Modifiers::ALT, Key::ArrowLeft)
            || i.pointer.button_pressed(egui::PointerButton::Extra1);
        let forward = i.consume_key(Modifiers::COMMAND, Key::CloseBracket)
            || i.consume_key(Modifiers::ALT, Key::ArrowRight)
            || i.pointer.button_pressed(egui::PointerButton::Extra2);
        (back, forward)
    });
    if !back && !forward {
        return;
    }
    if app.explorer.pane.is_some() {
        if back {
            app.explorer.pane_back();
        } else {
            app.explorer.pane_forward();
        }
    } else if app.active_tab == Tab::Explorer {
        if back {
            app.explorer.go_back();
        } else {
            app.explorer.go_forward();
        }
    }
}

fn take_text_event(input: &mut egui::InputState, text: &str) -> bool {
    let before = input.events.len();
    input
        .events
        .retain(|e| !matches!(e, Event::Text(t) if t == text));
    input.events.len() != before
}

fn bar_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .inner_margin(egui::Margin::symmetric(10, 4))
}

/// Height of the macOS title bar, which the top bar replaces; the window buttons are
/// vertically centered in it.
const TITLE_BAR_HEIGHT: f32 = 28.0;
/// Room left of the brand for the macOS close/minimize/zoom buttons.
const TRAFFIC_LIGHTS_WIDTH: f32 = 76.0;

/// With the native title bar hidden, dragging the top bar's background moves the
/// window and double-clicking it zooms. Widgets added afterwards take precedence.
fn title_bar_drag(ui: &mut egui::Ui) {
    let response = ui.interact(
        ui.max_rect(),
        egui::Id::new("title_bar_drag"),
        egui::Sense::click_and_drag(),
    );
    if response.drag_started_by(egui::PointerButton::Primary) {
        ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
    }
    if response.double_clicked() {
        let maximized = ui.input(|i| i.viewport().maximized.unwrap_or(false));
        ui.ctx()
            .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
    }
}

/// Brand prompt, tmux-style tab strip, and the terminal/help/settings buttons.
fn top_bar(
    ui: &mut egui::Ui,
    app: &mut App,
    show_help: &mut bool,
    page: &mut Option<Page>,
    terminal: &mut TerminalPane,
    unseen: &Unseen,
) {
    title_bar_drag(ui);
    ui.horizontal_centered(|ui| {
        if cfg!(target_os = "macos") {
            ui.add_space(TRAFFIC_LIGHTS_WIDTH);
        }
        brand(ui);
        ui.add_space(12.0);

        ui.spacing_mut().item_spacing.x = 4.0;
        for (i, tab) in Tab::all().iter().enumerate() {
            if i > 0 {
                ui.label(RichText::new("|").color(theme::BORDER_HI));
            }
            let selected = app.active_tab == *tab && page.is_none();
            if tab_button(ui, tab.label(), selected)
                .on_hover_text(format!("Shortcut: {}", i + 1))
                .clicked()
            {
                app.active_tab = *tab;
                *page = None;
            }
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if health_button(ui, &app.health(), unseen, *page == Some(Page::Logs)).clicked() {
                toggle_page(page, Page::Logs);
            }
            // Framed buttons, like Help's; a page or pane on show is selected.
            if ui
                .add(egui::Button::new("⚙").selected(*page == Some(Page::Settings)))
                .on_hover_text("Settings")
                .clicked()
            {
                toggle_page(page, Page::Settings);
            }
            if ui.button("?").on_hover_text("Help (? / F1)").clicked() {
                *show_help = !*show_help;
            }
            if ui
                .add(egui::Button::new(">_").selected(terminal.open))
                .on_hover_text("Terminal (Ctrl+`)")
                .clicked()
            {
                terminal.toggle();
            }
        });
    });
}

/// Open `which`, or close it if it is the page on show.
fn toggle_page(page: &mut Option<Page>, which: Page) {
    *page = if *page == Some(which) {
        None
    } else {
        Some(which)
    };
}

/// The app's health at a glance, opening the Health page: green while all is well,
/// amber or red by the worst of what is failing now (`App::health`) and what was
/// logged since the page was last open; the hover lists both.
fn health_button(
    ui: &mut egui::Ui,
    issues: &[HealthIssue],
    unseen: &Unseen,
    open: bool,
) -> egui::Response {
    // The pulse on the screen shows trouble; all well, the icon is plain.
    let worst = issues.first().map(|i| i.severity);
    let alert = if worst == Some(Severity::Error) || unseen.errors > 0 {
        Some(theme::ERROR)
    } else if worst.is_some() || unseen.warnings > 0 {
        Some(theme::WARN)
    } else {
        None
    };
    // Sized like the ⚙ button beside it: its glyph's box plus the padding.
    let font = egui::TextStyle::Button.resolve(ui.style());
    let glyph = ui
        .painter()
        .layout_no_wrap("⚙".to_string(), font, theme::TEXT)
        .size();
    let size = glyph + 2.0 * ui.spacing().button_padding;
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, open, "Health"));
    if ui.is_rect_visible(rect) {
        // Framed like the buttons beside it (`Button::selected`).
        let visuals = ui.style().interact_selectable(&response, open);
        ui.painter().rect(
            rect.expand(visuals.expansion),
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let color = visuals.text_color();
        // A glyph's ink is about three quarters of its row.
        let height = glyph.y * 0.74;
        monitor_icon(
            ui.painter(),
            rect.center(),
            height,
            color,
            alert.unwrap_or(color),
        );
    }
    response.on_hover_ui(|ui| {
        ui.set_max_width(460.0);
        if issues.is_empty() && unseen.errors == 0 && unseen.warnings == 0 {
            ui.label("All good");
        }
        for issue in issues {
            let color = match issue.severity {
                Severity::Error => theme::ERROR,
                Severity::Warn => theme::WARN,
            };
            ui.label(RichText::new(&issue.what).color(color));
            ui.label(RichText::new(&issue.detail).weak());
        }
        if unseen.errors > 0 || unseen.warnings > 0 {
            if !issues.is_empty() {
                ui.separator();
            }
            ui.label(format!(
                "Logged since you last looked: {} error{}, {} warning{}",
                unseen.errors,
                if unseen.errors == 1 { "" } else { "s" },
                unseen.warnings,
                if unseen.warnings == 1 { "" } else { "s" },
            ));
            if let Some(latest) = &unseen.latest {
                ui.label(RichText::new(&latest.message).weak());
            }
        }
        ui.add_space(4.0);
        ui.label(RichText::new("Click for the logs").weak());
    })
}

/// A screen with a heartbeat on it, `height` tall (the ink of a glyph beside it): the
/// screen's outline in `color`, the pulse in `pulse`.
fn monitor_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    height: f32,
    color: egui::Color32,
    pulse: egui::Color32,
) {
    let stroke = Stroke::new(1.3_f32, color);
    let screen = egui::Rect::from_center_size(center, egui::vec2(height * 1.15, height * 0.85));
    painter.rect_stroke(screen, 1.5, stroke, egui::StrokeKind::Middle);
    // The pulse across the screen: flat, a spike up, a deeper one down, flat.
    let (left, span) = (screen.left() + screen.width() * 0.12, screen.width() * 0.76);
    let amp = screen.height() * 0.30;
    let points = [
        (0.0, 0.0),
        (0.30, 0.0),
        (0.42, -1.0),
        (0.58, 1.0),
        (0.70, 0.0),
        (1.0, 0.0),
    ]
    .iter()
    .map(|(x, y)| egui::pos2(left + x * span, center.y + y * amp))
    .collect();
    painter.add(egui::Shape::line(points, Stroke::new(1.3_f32, pulse)));
}

/// `x4kas` in the app icon's style: a heavy x, an italic glowing teal 4, then a bold
/// kas. egui has one weight of its monospace font, so bold is overstruck.
fn brand(ui: &mut egui::Ui) {
    const SIZE: f32 = 16.0;
    /// Overstrike offsets that thicken the strokes: heavy for the x and 4, a little
    /// lighter for kas.
    const HEAVY: &[f32] = &[0.0, 0.5, 1.0];
    const SEMIBOLD: &[f32] = &[0.0, 0.6];
    /// Room after the 4 for its slant.
    const SLANT: f32 = 3.0;
    let galley = |text: &str, italics: bool| {
        let format = egui::TextFormat {
            font_id: egui::FontId::monospace(SIZE),
            color: theme::TEXT_BRIGHT,
            italics,
            ..Default::default()
        };
        ui.painter()
            .layout_job(egui::text::LayoutJob::single_section(
                text.to_owned(),
                format,
            ))
    };
    let (x, four, kas) = (galley("x", false), galley("4", true), galley("kas", false));
    let bold = HEAVY[HEAVY.len() - 1];
    let width = x.size().x + four.size().x + SLANT + kas.size().x + bold + SEMIBOLD[1];
    let height = x.size().y.max(four.size().y);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, "x4kas"));
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let overstrike = |pos: egui::Pos2, galley: &Arc<egui::Galley>, color, offsets: &[f32]| {
        for &dx in offsets {
            painter.galley_with_override_text_color(
                pos + egui::vec2(dx, 0.0),
                galley.clone(),
                color,
            );
        }
    };
    let mut pos = rect.left_top();
    overstrike(pos, &x, theme::TEXT_BRIGHT, HEAVY);
    pos.x += x.size().x + bold;
    // The glow: faint copies of the 4 in a ring around it.
    let glow = theme::ACCENT_BRIGHT.gamma_multiply(0.04);
    for (radius, steps) in [(1.0_f32, 12), (2.0, 16)] {
        for i in 0..steps {
            let angle = i as f32 / steps as f32 * std::f32::consts::TAU;
            let offset = egui::vec2(angle.cos(), angle.sin()) * radius;
            painter.galley_with_override_text_color(pos + offset, four.clone(), glow);
        }
    }
    overstrike(pos, &four, theme::ACCENT_BRIGHT, HEAVY);
    pos.x += four.size().x + SLANT;
    overstrike(pos, &kas, theme::TEXT_BRIGHT, SEMIBOLD);
}

/// A tab in the strip (also the Explorer's sub tabs). The active tab is inverted; a
/// hovered one is raised on a lighter surface.
pub(super) fn tab_button(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let padding = egui::vec2(6.0, 2.0);
    let font = egui::TextStyle::Button.resolve(ui.style());
    let text = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, theme::TEXT);
    let size = text.size() + 2.0 * padding;
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            label,
        )
    });
    if ui.is_rect_visible(rect) {
        let (fill, color) = if selected {
            (theme::ACCENT, theme::BG_DEEP)
        } else if response.hovered() {
            (theme::SURFACE_HI, theme::TEXT_BRIGHT)
        } else {
            (egui::Color32::TRANSPARENT, theme::TEXT)
        };
        let painter = ui.painter();
        if fill != egui::Color32::TRANSPARENT {
            painter.rect_filled(rect, 2.0, fill);
        }
        painter.galley_with_override_text_color(rect.min + padding, text, color);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// One decimal under 10s (a healthy node is usually under a second behind), whole seconds above.
fn format_seconds(secs: f64) -> String {
    if secs < 10.0 {
        format!("{secs:.1}")
    } else {
        format!("{secs:.0}")
    }
}

/// The connection chip's hover: the target, the node's details (version, sync, block
/// counts, last poll), the last error, and what a click does.
fn connection_details(ui: &mut egui::Ui, app: &App) {
    let node = &app.node;
    // The resolver's node URL is only known once connected.
    let url = node.node_url.as_deref().or(match app.connection {
        ActiveConnection::Url(ref url) => Some(url.as_str()),
        _ => None,
    });
    match app.connection {
        ActiveConnection::None => {}
        ActiveConnection::Url(_) => kv(ui, "Node", url.unwrap_or("—")),
        ActiveConnection::Resolver => kv(ui, "Resolver node", url.unwrap_or("choosing…")),
    }
    if let Some(ref info) = node.server_info {
        kv(ui, "Version", &info.server_version);
        kv(ui, "Synced", widgets::yes_no(info.is_synced));
        kv(ui, "UTXO index", widgets::yes_no(info.has_utxo_index));
        kv(ui, "DAA score", format_number(info.virtual_daa_score));
    }
    if let Some(ref dag) = node.dag_info {
        kv(
            ui,
            "Blocks / headers",
            format!(
                "{} / {}",
                format_number(dag.block_count),
                format_number(dag.header_count)
            ),
        );
    }
    if let Some(secs) = app.seconds_behind_tip(now_ms())
        && !app.paused
    {
        kv(ui, "Behind tip", format!("{}s", format_seconds(secs)));
    }
    if let Some(at) = node.last_refresh {
        let took = node
            .last_poll_duration_ms
            .map(|ms| format!(", took {ms:.0} ms"))
            .unwrap_or_default();
        kv(
            ui,
            "Last poll",
            format!("{} ago{took}", format_duration(at.elapsed())),
        );
    }
    let error = match node.connection_status {
        ConnectionStatus::Error(ref e) => Some(e.as_str()),
        _ => node.last_error.as_deref(),
    };
    if let Some(err) = error {
        kv(ui, "Error", RichText::new(err).color(theme::ERROR));
    }
}

/// The chain pipeline indicator ("Analyzing DAG (73%)", "Analyzer synced"…): the
/// stream's catch-up progress, with its phase, the stream's and the index writer's
/// details (position, coverage, speed, disk) and a Resync button on hover.
fn chain_chip(ui: &mut egui::Ui, app: &App, cmd_tx: &CommandSender) {
    match app.connection {
        ActiveConnection::None => return,
        ActiveConnection::Resolver => {
            widgets::divider(ui);
            widgets::status_chip(
                ui,
                "chain_status",
                "○ Analyzer n/a",
                theme::TEXT_DIM,
                |ui| kv(ui, "Status", "Needs a direct node (URL), not the resolver"),
            );
            return;
        }
        ActiveConnection::Url(_) => {}
    }

    let status = &app.chain;
    let tip = app.node.server_info.as_ref().map(|s| s.virtual_daa_score);
    let fraction = tip.and_then(|tip| status.fraction(tip));
    // The chip keeps to a few words; the phase and what it is doing go in the hover.
    let (text, color, phase, summary) = match status.phase {
        ChainPhase::Idle => return,
        _ if app.paused => (
            "⏸ Analyzer paused".into(),
            theme::TEXT_DIM,
            "Paused",
            "Not fetching until resumed",
        ),
        ChainPhase::Opening => (
            "◌ Analyzing DAG".into(),
            theme::TEXT_DIM,
            "Opening",
            "Opening the index store",
        ),
        ChainPhase::WaitingForNode => (
            "◌ Analyzing DAG".into(),
            theme::TEXT_DIM,
            "Waiting for node",
            "Waiting for the node to connect and sync",
        ),
        ChainPhase::Seeking => (
            "◐ Analyzing DAG".into(),
            theme::WARN,
            "Seeking",
            "Skipping to the last 24 hours",
        ),
        ChainPhase::CatchingUp => (
            match fraction {
                Some(f) => format!("◐ Analyzing DAG ({:.0}%)", f * 100.0),
                None => "◐ Analyzing DAG".into(),
            },
            theme::WARN,
            "Catching up",
            "Catching up to the DAG tip",
        ),
        ChainPhase::Live if status.backlog > 0 => (
            "● Analyzer writing".into(),
            theme::OK,
            "Live",
            "Up to date; writing the latest batches",
        ),
        ChainPhase::Live => ("● Analyzer synced".into(), theme::OK, "Live", "Up to date"),
        ChainPhase::Error(_) => (
            "× Analyzer error".into(),
            theme::ERROR,
            "Error",
            "Request failed, retrying",
        ),
    };
    let (text, color, phase) = match status.write_error {
        Some(_) => ("× Analyzer error".to_string(), theme::ERROR, "Write error"),
        None => (text, color, phase),
    };

    widgets::divider(ui);
    let can_resync = !matches!(status.phase, ChainPhase::Opening);
    let details = |ui: &mut egui::Ui| {
        kv(ui, "Phase", phase);
        // Distance to the tip once known, otherwise what the task is doing.
        match tip.and_then(|tip| status.behind(tip)) {
            Some((daa, time)) => kv(
                ui,
                "Status",
                format!(
                    "{} DAA ({} seconds) behind DAG Tip",
                    format_number(daa),
                    format_number(time.as_secs())
                ),
            ),
            None => kv(ui, "Status", summary),
        }
        let frequency = if app.paused {
            Some("Paused".to_string())
        } else {
            chain_stream::poll_interval(&status.phase).map(|d| {
                if d < Duration::from_secs(1) {
                    format!("Every {} ms", d.as_millis())
                } else {
                    format!("Every {}", format_duration(d))
                }
            })
        };
        if let Some(frequency) = frequency {
            kv(ui, "Poll frequency", frequency);
        }
        if let ChainPhase::Error(ref err) = status.phase {
            kv(ui, "Error", RichText::new(err).color(theme::ERROR));
        }
        if let Some(ref err) = status.write_error {
            kv(ui, "Write error", RichText::new(err).color(theme::ERROR));
        }
        match status.started_from {
            Some(StartPoint::Index(Some(saved))) => {
                let age = saved.elapsed().unwrap_or_default();
                kv(
                    ui,
                    "Started from",
                    format!("index position (written {} ago)", format_duration(age)),
                );
            }
            Some(StartPoint::Index(None)) => kv(ui, "Started from", "index position"),
            Some(StartPoint::PruningPoint) => kv(ui, "Started from", "pruning point"),
            Some(StartPoint::LastDay) => kv(ui, "Started from", "the backfill window"),
            None => {}
        }
        if status.phase == ChainPhase::CatchingUp {
            if let Some(rate) = status.daa_per_sec {
                kv(ui, "Speed", format!("{} DAA/s", format_number(rate as u64)));
            }
            if let Some(eta) = tip.and_then(|tip| status.eta(tip)) {
                kv(ui, "Time left", format!("~{}", format_duration(eta)));
            }
        }
        kv(ui, "Chain blocks", format_number(status.blocks_processed));

        widgets::subheader(ui, "Index");
        ui.end_row();
        kv(ui, "Transactions", format_number(status.txs_indexed));
        kv(ui, "Blocks", format_number(status.blocks_indexed));
        kv(ui, "Addresses", format_number(status.addresses));
        if let Some(hours) = status.slab_hours {
            let pending = app.index_settings.slab_hours;
            let mut text = format!("{} × {hours}h", status.slabs);
            if pending != hours {
                text.push_str(&format!(" ({pending}h after a Resync)"));
            }
            kv(ui, "Slabs", text);
        }
        kv(ui, "Retention", app.index_settings.retention.label());
        // Stretches the index skipped; queries over them say so too.
        if let Some(newest) = status.gaps.last() {
            let span = format!(
                "{} – {} ({})",
                format_utc(newest.from_ms),
                format_utc(newest.to_ms),
                format_duration_ms(newest.to_ms - newest.from_ms)
            );
            kv(
                ui,
                "Gaps",
                match status.gaps.len() {
                    1 => span,
                    n => format!("{n}, the newest {span}"),
                },
            );
        }
        if let Some(format) = status.rebuilt_from {
            kv(
                ui,
                "Rebuilt",
                format!(
                    "the index on disk was format {format}; this version needs {}",
                    x4kas_core::index::FORMAT_VERSION
                ),
            );
        }
        if let Some(pos) = status.position {
            kv(
                ui,
                "Position",
                format!(
                    "DAA {} ({} ago)",
                    format_number(pos.daa_score),
                    format_duration(Duration::from_millis(now_ms().saturating_sub(pos.time_ms)))
                ),
            );
        }
        if let Some((from, to)) = status.coverage {
            kv(
                ui,
                "Covers",
                format!(
                    "{} → {} ago",
                    format_duration(Duration::from_millis(now_ms().saturating_sub(from))),
                    format_duration(Duration::from_millis(
                        now_ms().saturating_sub(to.min(now_ms()))
                    ))
                ),
            );
        }
        if let Some(rate) = status.tx_per_sec {
            kv(
                ui,
                "Write speed",
                format!("{} tx/s", format_number(rate as u64)),
            );
        }
        kv(ui, "Queued batches", status.backlog.to_string());
        kv(
            ui,
            "On disk",
            format!(
                "{} MB in {} slabs",
                status.disk_bytes / (1024 * 1024),
                status.slabs
            ),
        );
        if status.unresolved_reorgs > 0 {
            kv(
                ui,
                "Reorgs past coverage",
                format_number(status.unresolved_reorgs),
            );
        }
        if status.cluster_cap_hits > 0 {
            kv(
                ui,
                "Cluster merges refused (size cap)",
                format_number(status.cluster_cap_hits),
            );
        }
    };
    widgets::status_chip_with(ui, "chain_status", &text, color, details, |ui| {
        ui.add_space(6.0);
        if ui
            .add_enabled(can_resync, widgets::primary_button("Resync"))
            .on_hover_text(
                "Delete the index and the analytics and rebuild them from the node, \
                 from scratch",
            )
            .clicked()
        {
            let _ = cmd_tx.send(UiCommand::Resync);
        }
    });
}

/// The connection chip's text and color: the connection's state, and once connected
/// the node's sync state folded in ("Connected" is a synced node). The target and
/// every detail are in the hover.
fn connection_summary(app: &App) -> (String, egui::Color32) {
    let target = match app.connection {
        ActiveConnection::Url(_) => "node",
        ActiveConnection::Resolver => "public resolver",
        ActiveConnection::None => return ("● Not connected".to_string(), theme::ERROR),
    };
    match app.node.connection_status {
        ConnectionStatus::Connected => match app.node.server_info {
            None => ("◌ Connected".to_string(), theme::TEXT_DIM),
            Some(ref info) if info.is_synced => ("● Connected".to_string(), theme::OK),
            Some(_) => ("◐ Connected, node syncing".to_string(), theme::WARN),
        },
        ConnectionStatus::Connecting => (format!("◌ Connecting to {target}…"), theme::WARN),
        ConnectionStatus::Disconnected => ("● Disconnected".to_string(), theme::ERROR),
        ConnectionStatus::Error(_) => ("× Connection error".to_string(), theme::ERROR),
    }
}

/// Connection (click to change), network, DAA score, poll latency and pause.
fn status_bar(
    ui: &mut egui::Ui,
    app: &mut App,
    connection: &mut ConnectionWindow,
    cmd_tx: &CommandSender,
) {
    ui.horizontal(|ui| {
        let (text, color) = connection_summary(app);
        if ui
            .selectable_label(connection.open, RichText::new(text).color(color))
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_ui(|ui| {
                widgets::kv_grid(ui, "connection_status", |ui| connection_details(ui, app));
                ui.add_space(4.0);
                ui.label(RichText::new("Click to change the connection").weak());
            })
            .clicked()
        {
            connection.toggle();
        }
        chain_chip(ui, app, cmd_tx);

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let pause_label = if app.paused {
                "▶ Resume"
            } else {
                "⏸ Pause"
            };
            if ui
                .selectable_label(app.paused, pause_label)
                .on_hover_text("Pause / resume polling (P)")
                .clicked()
            {
                app.paused = !app.paused;
            }

            if let Some(ref info) = app.node.server_info {
                widgets::divider(ui);
                // Colored by how far the view lags the DAG tip; while paused the view
                // is deliberately frozen, so no lag is implied.
                let behind = app.seconds_behind_tip(now_ms());
                let color = match behind {
                    _ if app.paused => theme::TEXT_DIM,
                    Some(s) if s > 30.0 => theme::ERROR,
                    Some(s) if s > 10.0 => theme::WARN,
                    _ => theme::TEXT,
                };
                let daa =
                    ui.label(RichText::new(format_number(info.virtual_daa_score)).color(color));
                if app.paused {
                    let since = app
                        .node
                        .last_refresh
                        .map(|at| format!(", last poll {} ago", format_duration(at.elapsed())))
                        .unwrap_or_default();
                    daa.on_hover_text(format!("Polling paused{since}"));
                } else if let Some(secs) = behind {
                    daa.on_hover_text(format!("{} seconds behind tip", format_seconds(secs)));
                }
                widgets::field_label(ui, "daa");
                widgets::divider(ui);
                ui.label(RichText::new(&info.network_id).color(theme::ACCENT));
            }
        });
    });
}
