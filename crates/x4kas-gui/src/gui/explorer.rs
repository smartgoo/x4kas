//! Explorer tab: browser-like sub tabs over block, address and transaction pages
//! (`x4kas_core::explorer`), each with a search field and back/forward history. The
//! first tab is the pinned Home (search hints, latest blocks, recently viewed, the top
//! sending and receiving addresses and the protocols by transaction count): it is
//! always there, and a search or a click from it opens a new tab. The pages are modeled
//! on the classic Kaspa explorers, with the index's extras (acceptance, fees, resolved
//! inputs, clusters) folded in, plus a page per protocol listing its indexed
//! transactions. While the tab draws, a click on any address, block hash
//! or transaction id navigates the active sub tab (`widgets::set_in_explorer`); the
//! right-click menu opens it in a new one or in the info pane (`gui/pane.rs`, which
//! shares the pages' core pieces: `block_overview`, `block_transactions`,
//! `tx_overview`, `tx_inputs`, `tx_outputs`). Links from anywhere else in the app
//! always open a new tab (or switch to the one already on the page). The 🕓 button in
//! the nav bar opens a thin pane on the left with the recently viewed pages.

use std::collections::HashMap;

use eframe::egui::{
    self, Align2, Button, CornerRadius, RichText, Sense, Stroke, StrokeKind, TextEdit, Ui,
    text::{CCursor, CCursorRange},
    vec2,
};
use egui_extras::Column;

use super::actions;
use super::address;
use super::analytics::{self, panel_card};
use super::theme;
use super::widgets::{
    CARD_GAP, address as address_widget, block_hash, card, card_with_header, command_key,
    copy_value, copy_value_of, kv, kv_columns, kv_grid, kv_with, label_search_popup, link_table,
    open_page, or_dash, page_table, placeholder, primary_button, set_in_explorer, subheader,
    table_header, table_row_height, table_rows, transaction_id, transaction_id_in_block,
    weighted_columns, yes_no,
};
use x4kas_core::app::{AnalyticsPanel, App, ConnectionStatus, ExportOrigin};
use x4kas_core::controller::{CommandSender, UiCommand};
use x4kas_core::explorer::{
    AddressPageData, BlockView, ExplorerPage, PageData, PageLoad, ProtocolPageData, TxStatus,
    TxView, parse_query,
};
use x4kas_core::format::{
    format_duration, format_kas, format_number, format_when, now_ms, shorten_middle,
};
use x4kas_core::index::cluster::CHANGE_THRESHOLD;
use x4kas_core::tx_inspect::TransactionProtocol;

/// Blocks listed on the Home page.
const LATEST_BLOCKS: usize = 25;
/// Bytes (or characters) of a payload shown on a transaction page; the copy icon copies
/// all of it.
const PAYLOAD_PREVIEW: usize = 256;
/// Rows a page's table shows before scrolling.
const TABLE_MAX_HEIGHT: f32 = 420.0;
/// The height of a block's parents, children and merge set lists before scrolling.
const HASH_LIST_HEIGHT: f32 = 160.0;
/// The recents pane's default width and the range it resizes within.
const RECENTS_WIDTH: f32 = 300.0;
const RECENTS_WIDTH_RANGE: std::ops::RangeInclusive<f32> = 220.0..=480.0;
/// Below this width Home's Top Senders, Top Receivers and Protocols cards wrap.
const HOME_ANALYTICS_CARD: f32 = 360.0;
/// A sub tab's inner padding.
const TAB_PADDING: egui::Vec2 = vec2(10.0, 6.0);
/// Characters of a sub tab's title before it is shortened in the middle.
const TAB_TITLE_MAX: usize = 30;
/// The side of a sub tab's close button.
const TAB_CLOSE_SIZE: f32 = 15.0;
/// The corner radius of a sub tab's top.
const TAB_RADIUS: u8 = 5;

/// The tab's own state: the search drafts and the address page's forms.
pub struct ExplorerUi {
    /// Per sub tab id: the page the draft was set from, and the draft.
    drafts: HashMap<u64, (ExplorerPage, String)>,
    /// The label matches popup is showing under the search field.
    search_open: bool,
    /// Focus the search field on the next frame (Ctrl+L).
    pub focus_search: bool,
    /// The recently viewed pane on the left is open: by default, and remembered across
    /// launches (`Prefs`).
    pub recents_open: bool,
    /// The active sub tab last frame, to scroll a newly active one into view.
    shown_tab: Option<u64>,
    /// A page's Retry was clicked (the pages draw with `&App`; `show` reloads it).
    reload: Option<ExplorerPage>,
    /// "Clear" on a Recently viewed card was clicked.
    clear_recent: bool,
}

impl Default for ExplorerUi {
    fn default() -> Self {
        Self {
            drafts: HashMap::new(),
            search_open: false,
            focus_search: false,
            recents_open: true,
            shown_tab: None,
            reload: None,
            clear_recent: false,
        }
    }
}

impl ExplorerUi {
    pub fn show(&mut self, ui: &mut Ui, app: &mut App, cmd_tx: &CommandSender) {
        set_in_explorer(ui.ctx(), true);
        self.tab_strip(ui, app);
        self.nav_bar(ui, app, cmd_tx);
        ui.add_space(CARD_GAP);

        // Ask for the active page once connected; a failed load waits for a reload.
        let page = app.explorer.active_tab().page.clone();
        let connected = matches!(app.node.connection_status, ConnectionStatus::Connected);
        if connected && app.explorer.needs_load(&page) {
            app.explorer.start_loading(page.clone());
            let _ = cmd_tx.send(UiCommand::ExplorerLoad(page.clone()));
        }

        if self.recents_open {
            egui::SidePanel::left("explorer_recents")
                .resizable(true)
                // The card's border is the edge; a panel line beside it would be a stray.
                .show_separator_line(false)
                .default_width(RECENTS_WIDTH)
                .width_range(RECENTS_WIDTH_RANGE)
                .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                    right: CARD_GAP as i8,
                    ..Default::default()
                }))
                .show_inside(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            recent_card(ui, app, &mut self.clear_recent);
                        });
                });
        }
        actions::bar(ui, app, &page, cmd_tx);
        // One scroll position per page of each sub tab, so a page opens at its top and
        // comes back (through the history) where it was.
        let tab_id = app.explorer.active_tab().id;
        egui::ScrollArea::vertical()
            .id_salt(("explorer_page", tab_id, &page))
            .auto_shrink(false)
            .show(ui, |ui| {
                self.page(ui, app, &page, connected, cmd_tx);
            });
        if let Some(page) = self.reload.take() {
            app.explorer.start_loading(page.clone());
            let _ = cmd_tx.send(UiCommand::ExplorerLoad(page));
        }
        if std::mem::take(&mut self.clear_recent) {
            app.explorer.clear_recent();
        }
        set_in_explorer(ui.ctx(), false);
    }

    /// New tab (Ctrl+T: Home with the search focused, where a search opens a tab),
    /// close tab (Ctrl+W) and focus the search field (Ctrl+L).
    pub fn handle_shortcuts(&mut self, ctx: &egui::Context, app: &mut App) {
        let m = egui::Modifiers::COMMAND;
        if ctx.input_mut(|i| i.consume_key(m, egui::Key::T)) {
            app.explorer.go_home();
            self.focus_search = true;
        }
        if ctx.input_mut(|i| i.consume_key(m, egui::Key::W)) {
            let active = app.explorer.active;
            self.drafts.remove(&app.explorer.tabs[active].id);
            app.explorer.close_tab(active);
        }
        if ctx.input_mut(|i| i.consume_key(m, egui::Key::L)) {
            self.focus_search = true;
        }
    }

    /// The sub tabs, like a browser's, in one row over a rule: a click activates, the ×
    /// in the tab or a middle click closes (not Home, which is pinned), + goes Home to
    /// search for a page to open in a new tab. The tabs scroll sideways once they
    /// overflow (a newly active tab is scrolled into view); + stays put after them.
    fn tab_strip(&mut self, ui: &mut Ui, app: &mut App) {
        let mut activate = None;
        let mut close = None;
        let mut open = false;
        let font = tab_font(ui);
        let tab_height = ui.fonts_mut(|f| f.row_height(&font)) + 2.0 * TAB_PADDING.y;
        let cmd = command_key(ui.ctx());
        // The rule the tabs sit on; the active tab's fill covers its share of it.
        let strip = ui.available_rect_before_wrap();
        let baseline = strip.top() + tab_height - 0.5;
        ui.painter().hline(
            strip.x_range(),
            baseline,
            Stroke::new(1.0_f32, theme::BORDER),
        );
        let active_id = app.explorer.active_tab().id;
        let reveal = self.shown_tab != Some(active_id);
        self.shown_tab = Some(active_id);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            let plus = RichText::new("+")
                .color(theme::ACCENT)
                .size(font.size + 2.0);
            let plus_width = ui
                .painter()
                .layout_no_wrap(plus.text().to_string(), font.clone(), theme::ACCENT)
                .size()
                .x
                + 2.0 * ui.spacing().button_padding.x
                + 2.0 * ui.spacing().item_spacing.x;
            egui::ScrollArea::horizontal()
                .id_salt("explorer_tabs")
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .auto_shrink([true, true])
                .max_width(ui.available_width() - plus_width)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        for (i, tab) in app.explorer.tabs.iter().enumerate() {
                            let title = tab_title(app, &tab.page);
                            let selected = i == app.explorer.active;
                            let response =
                                sub_tab(ui, tab.id, &title, selected, !tab.is_home(), tab_height);
                            if selected && reveal {
                                response.tab.scroll_to_me(None);
                            }
                            match &tab.page {
                                ExplorerPage::Home => response
                                    .tab
                                    .on_hover_text("Home: search, latest blocks, recently viewed"),
                                page => response.tab.on_hover_text(page.query()),
                            };
                            if let Some(close_response) = response.close {
                                close_response.on_hover_text(format!("Close tab ({cmd}+W)"));
                            }
                            if response.clicked {
                                activate = Some(i);
                            }
                            if response.closed {
                                close = Some(i);
                            }
                        }
                    });
                });
            if ui
                .add(Button::new(plus).frame(false))
                .on_hover_text(format!("New tab: search from Home ({cmd}+T)"))
                .clicked()
            {
                open = true;
            }
        });
        if let Some(i) = activate {
            app.explorer.active = i;
        }
        if let Some(i) = close {
            self.drafts.remove(&app.explorer.tabs[i].id);
            app.explorer.close_tab(i);
        }
        if open {
            app.explorer.go_home();
            self.focus_search = true;
        }
    }

    /// Back, forward, reload and the search field, like a browser's address bar.
    fn nav_bar(&mut self, ui: &mut Ui, app: &mut App, cmd_tx: &CommandSender) {
        let tab = app.explorer.active_tab();
        let (id, page) = (tab.id, tab.page.clone());
        let can_back = !tab.back.is_empty();
        let can_forward = !tab.forward.is_empty();
        let loading = matches!(app.explorer.load(&page), Some(PageLoad::Loading));
        let can_reload = page.is_loadable() && !loading;
        // The draft follows the page, like a URL bar, until the user types.
        let draft = match self.drafts.get_mut(&id) {
            Some((from, draft)) if *from == page => draft,
            _ => {
                self.drafts
                    .insert(id, (page.clone(), page.query().to_string()));
                &mut self.drafts.get_mut(&id).expect("just inserted").1
            }
        };

        let mut go = None;
        let mut back = false;
        let mut forward = false;
        let mut reload = false;
        let mut submitted = false;
        let mut escaped = false;
        let mut field = None;
        ui.horizontal(|ui| {
            ui.toggle_value(&mut self.recents_open, "🕓")
                .on_hover_text("Recently viewed pages");
            back = ui
                .add_enabled(can_back, Button::new("◀"))
                .on_hover_text("Back")
                .clicked();
            forward = ui
                .add_enabled(can_forward, Button::new("▶"))
                .on_hover_text("Forward")
                .clicked();
            reload = ui
                .add_enabled(can_reload, Button::new("⟳"))
                .on_hover_text("Reload this page from the node")
                .clicked();
            let go_width = 60.0;
            let response = ui.add(
                TextEdit::singleline(draft)
                    .hint_text(
                        "Address, block hash or transaction id, or a label such as \"Bybit\"",
                    )
                    .desired_width(ui.available_width() - go_width),
            );
            if self.focus_search {
                // Focus with everything selected, like a URL bar: typing replaces the
                // page's id instead of appending to it.
                response.request_focus();
                let mut state = TextEdit::load_state(ui.ctx(), response.id).unwrap_or_default();
                state.cursor.set_char_range(Some(CCursorRange::two(
                    CCursor::new(0),
                    CCursor::new(draft.chars().count()),
                )));
                TextEdit::store_state(ui.ctx(), response.id, state);
                self.focus_search = false;
            }
            if response.changed() {
                self.search_open = true;
            }
            submitted = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            escaped = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape));
            field = Some(response);
            if ui.add(primary_button("Go")).clicked() {
                submitted = true;
            }
        });
        if submitted {
            match parse_query(draft) {
                Some(target) => go = Some(target),
                // Enter on a label search takes its first match.
                None => match app.labels.search(draft).into_iter().next() {
                    Some((addr, _)) => go = Some(ExplorerPage::Address(addr.to_string())),
                    None => self.search_open = true,
                },
            }
        }
        // Label matches, when the field isn't an address or an id.
        if let Some(field) = field
            && parse_query(draft).is_none()
            && let Some(addr) =
                label_search_popup(ui, &field, &mut self.search_open, draft, &app.labels)
        {
            go = Some(ExplorerPage::Address(addr));
        }
        // Esc puts the page's id back, like a URL bar.
        if escaped {
            self.drafts.remove(&id);
            self.search_open = false;
        }

        if back {
            app.explorer.go_back();
        }
        if forward {
            app.explorer.go_forward();
        }
        if reload {
            app.explorer.start_loading(page.clone());
            let _ = cmd_tx.send(UiCommand::ExplorerLoad(page));
        }
        if let Some(target) = go {
            app.explorer.navigate(target);
            self.search_open = false;
            // A search from Home opened a tab: Home's own field starts over.
            if app.explorer.active_tab().id != id {
                self.drafts.remove(&id);
            }
        }
    }

    fn page(
        &mut self,
        ui: &mut Ui,
        app: &mut App,
        page: &ExplorerPage,
        connected: bool,
        cmd_tx: &CommandSender,
    ) {
        let mut load = app.explorer.load(page);
        // A lookup already resolved: show what it resolved to (the tab was moved on,
        // but the lookup can come back through the history).
        if let Some(PageLoad::Ready(data)) = load
            && let PageData::Redirect(target) = &**data
        {
            load = app.explorer.load(target);
        }
        match (page, load) {
            (ExplorerPage::Home, _) => home(ui, app, self.recents_open, &mut self.clear_recent),
            (_, None) if !connected => card(ui, "Explorer", |ui| {
                placeholder(ui, "Connect to a node to load this page.");
            }),
            (_, None | Some(PageLoad::Loading)) => card(ui, page.title().as_str(), |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading…");
                });
            }),
            (_, Some(PageLoad::Failed(error))) => card(ui, "Not found", |ui| {
                copy_value(ui, page.query(), "Copy");
                ui.add_space(4.0);
                ui.label(RichText::new(error).color(theme::ERROR));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(connected, Button::new("Retry"))
                        .on_hover_text("Ask the node and the index again")
                        .clicked()
                    {
                        self.reload = Some(page.clone());
                    }
                    ui.label(
                        RichText::new("once the node or the index has it (also ⟳ above)").weak(),
                    );
                });
            }),
            (_, Some(PageLoad::Ready(data))) => match &**data {
                PageData::Block(view) => block_page(ui, app, view),
                PageData::Address(data) => address_page(ui, app, page.query(), data, cmd_tx),
                PageData::Transaction(view) => tx_page(ui, app, view),
                PageData::Protocol(data) => protocol_page(ui, data, cmd_tx),
                PageData::Redirect(_) => placeholder(ui, "Resolving…"),
            },
        }
    }
}

/// The address page's cards: the header, the body's (`address::body`) and, for a
/// watched address, the watch card. The info pane draws the same.
fn address_page(
    ui: &mut Ui,
    app: &App,
    addr: &str,
    data: &AddressPageData,
    cmd_tx: &CommandSender,
) {
    card(ui, "Address", |ui| {
        address::header(ui, app, addr);
        if let Some(error) = &data.error {
            ui.label(RichText::new(error).color(theme::ERROR));
        }
    });
    ui.add_space(CARD_GAP);
    address::body(ui, app, addr, &data.view, data.loading_more, cmd_tx);
    address::watch_card(ui, app, addr);
}

/// A sub tab's title: a labelled address shows its label.
fn tab_title(app: &App, page: &ExplorerPage) -> String {
    let title = match page {
        ExplorerPage::Address(addr) => app
            .labels
            .name(addr)
            .map(str::to_string)
            .unwrap_or_else(|| page.title()),
        _ => page.title(),
    };
    // The tab says when its page is still loading or didn't load.
    match app.explorer.load(page) {
        Some(PageLoad::Loading) => format!("⟳ {title}"),
        Some(PageLoad::Failed(_)) => format!("⚠ {title}"),
        _ => title,
    }
}

/// The sub tabs' font: a size over the body's.
fn tab_font(ui: &Ui) -> egui::FontId {
    let mut font = egui::TextStyle::Button.resolve(ui.style());
    font.size += 1.0;
    font
}

/// A drawn [`sub_tab`]: its responses (for hover texts and scrolling) and what a
/// click did.
struct SubTabResponse {
    tab: egui::Response,
    /// The close button's response, when the tab is closable.
    close: Option<egui::Response>,
    /// The tab was clicked to activate it.
    clicked: bool,
    /// The tab was closed (its × or a middle click).
    closed: bool,
}

/// One sub tab: a raised, top-rounded block on the strip's rule, the active one on the
/// lighter surface with an accent line along its top, and (when `closable`) a close
/// button grouped into its right end, visible while the tab is active or hovered. A
/// middle click closes too.
fn sub_tab(
    ui: &mut Ui,
    id: u64,
    title: &str,
    selected: bool,
    closable: bool,
    height: f32,
) -> SubTabResponse {
    let font = tab_font(ui);
    let title = shorten_middle(title, TAB_TITLE_MAX);
    let text = ui
        .painter()
        .layout_no_wrap(title, font.clone(), theme::TEXT);
    let close_room = if closable {
        TAB_PADDING.x * 0.6 + TAB_CLOSE_SIZE
    } else {
        0.0
    };
    let width = text.size().x + 2.0 * TAB_PADDING.x + close_room;
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let widget_id = ui.id().with(("explorer_tab", id));
    // The close button sits on top of the tab: registered after it, so it gets the click.
    let close_rect = egui::Rect::from_center_size(
        egui::pos2(
            rect.right() - TAB_PADDING.x * 0.7 - TAB_CLOSE_SIZE / 2.0,
            rect.center().y,
        ),
        egui::Vec2::splat(TAB_CLOSE_SIZE),
    );
    let close = closable.then(|| ui.interact(close_rect, widget_id.with("close"), Sense::click()));
    let close_hovered = close.as_ref().is_some_and(|r| r.hovered());
    let hovered = response.hovered() || close_hovered;
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            text.text(),
        )
    });

    if ui.is_rect_visible(rect) {
        let (fill, stroke, color) = if selected {
            (theme::SURFACE_HI, theme::BORDER_HI, theme::TEXT_BRIGHT)
        } else if hovered {
            (theme::SURFACE, theme::BORDER_HI, theme::TEXT)
        } else {
            (theme::SURFACE, theme::BORDER, theme::TEXT_DIM)
        };
        let corners = CornerRadius {
            nw: TAB_RADIUS,
            ne: TAB_RADIUS,
            sw: 0,
            se: 0,
        };
        let painter = ui.painter();
        // The active tab reaches over the rule so it joins the page below.
        let body = if selected {
            rect.with_max_y(rect.bottom() + 1.0)
        } else {
            rect
        };
        painter.rect_filled(body, corners, fill);
        // Sides and the rounded top only: the outline is drawn on a taller rect whose
        // bottom edge is clipped away, since the rule under the strip (or, for the
        // active tab, the page) is the bottom.
        painter.with_clip_rect(body).rect_stroke(
            body.with_max_y(body.bottom() + 2.0 * f32::from(TAB_RADIUS)),
            corners,
            Stroke::new(1.0_f32, stroke),
            StrokeKind::Inside,
        );
        if selected {
            painter.line_segment(
                [
                    egui::pos2(rect.left() + 4.0, rect.top() + 1.5),
                    egui::pos2(rect.right() - 4.0, rect.top() + 1.5),
                ],
                Stroke::new(2.0_f32, theme::ACCENT),
            );
        }
        let text_pos = egui::pos2(
            rect.left() + TAB_PADDING.x,
            rect.center().y - text.size().y / 2.0,
        );
        painter.galley_with_override_text_color(text_pos, text, color);
        if closable && (selected || hovered) {
            let color = if close_hovered {
                painter.rect_filled(close_rect, 3.0, theme::BORDER_HI);
                theme::TEXT_BRIGHT
            } else {
                theme::TEXT_DIM
            };
            painter.text(close_rect.center(), Align2::CENTER_CENTER, "×", font, color);
        }
    }
    let close_clicked = close.as_ref().is_some_and(|r| r.clicked());
    let closed = close_clicked || (closable && response.middle_clicked());
    let clicked = response.clicked() && !close_clicked;
    SubTabResponse {
        tab: response.on_hover_cursor(egui::CursorIcon::PointingHand),
        close,
        clicked,
        closed,
    }
}

/// A timestamp as UTC and how long ago.
fn when(ms: u64) -> String {
    format_when(ms)
}

fn kas(sompi: u64) -> String {
    format!("{} KAS", format_kas(sompi as f64, 8))
}

// --- Home ---

/// Search hints, the newest blocks from the node and the pages viewed recently (unless
/// the recents pane already shows them beside the page), then the addresses sending
/// and receiving the most transactions and the protocols by transaction count (the
/// analytics cards, with their time windows).
fn home(ui: &mut Ui, app: &mut App, recents_open: bool, clear_recent: &mut bool) {
    card(ui, "Explorer", |ui| {
        ui.label(
            "Search for a Kaspa address, a block hash or a transaction id above; it opens in a new tab.",
        );
    });
    ui.add_space(CARD_GAP);
    if recents_open {
        card(ui, "Latest blocks", |ui| latest_blocks(ui, app));
    } else {
        weighted_columns(ui, [1.0, 1.0], 360.0, |[left, right]| {
            card(left, "Latest blocks", |ui| latest_blocks(ui, app));
            recent_card(right, app, clear_recent);
        });
    }
    ui.add_space(CARD_GAP);
    weighted_columns(
        ui,
        [1.0, 1.0, 0.8],
        HOME_ANALYTICS_CARD,
        |[senders, receivers, protocols]| {
            panel_card(
                senders,
                app,
                "Top Senders",
                AnalyticsPanel::TopSenders,
                |ui, app, view| {
                    analytics::addresses(ui, app, view.map(|v| v.top_senders.as_slice()), "sender")
                },
            );
            panel_card(
                receivers,
                app,
                "Top Receivers",
                AnalyticsPanel::TopReceivers,
                |ui, app, view| {
                    analytics::addresses(
                        ui,
                        app,
                        view.map(|v| v.top_receivers.as_slice()),
                        "receiver",
                    )
                },
            );
            panel_card(
                protocols,
                app,
                "Protocols",
                AnalyticsPanel::Protocols,
                analytics::protocols,
            );
        },
    );
}

/// The "Recently viewed" card with its Clear button (on Home and in the recents pane).
fn recent_card(ui: &mut Ui, app: &App, clear: &mut bool) {
    let any = app.explorer.recent().next().is_some();
    card_with_header(
        ui,
        "Recently viewed",
        clear,
        |ui, clear| {
            if any
                && ui
                    .small_button("Clear")
                    .on_hover_text("Forget the recently viewed pages")
                    .clicked()
            {
                *clear = true;
            }
        },
        |ui, _| recent(ui, app),
    );
}

/// The newest blocks the DAG visualizer has seen, newest DAA score first.
fn latest_blocks(ui: &mut Ui, app: &App) {
    let blocks: Vec<_> = app
        .node
        .dag_visualizer
        .columns
        .iter()
        .rev()
        .flat_map(|(_, blocks)| blocks.iter().rev())
        .take(LATEST_BLOCKS)
        .collect();
    if blocks.is_empty() {
        placeholder(ui, "Waiting for blocks from the node…");
        return;
    }
    ui.push_id("latest_blocks", |ui| {
        let row_height = table_row_height(ui);
        let table = page_table(ui, TABLE_MAX_HEIGHT)
            .column(Column::remainder().at_least(140.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(60.0));
        table_header(table, &["Block", "DAA score", "Parents"]).body(|body| {
            table_rows(body, row_height, blocks.len(), |row| {
                let block = blocks[row.index()];
                row.col(|ui| {
                    block_hash(ui, &block.hash, false);
                });
                row.col(|ui| {
                    ui.label(format_number(block.daa_score));
                });
                row.col(|ui| {
                    ui.label(block.parents.len().to_string());
                });
            });
        });
    });
}

/// The recently viewed pages, newest first (the Home card and the recents pane).
fn recent(ui: &mut Ui, app: &App) {
    let mut any = false;
    kv_grid(ui, "recent_pages", |ui| {
        for page in app.explorer.recent() {
            any = true;
            match page {
                ExplorerPage::Block(hash) => kv_with(ui, "Block", |ui| {
                    block_hash(ui, hash, false);
                }),
                ExplorerPage::Address(addr) => kv_with(ui, "Address", |ui| {
                    address_widget(ui, addr);
                }),
                ExplorerPage::Transaction { txid, block } => kv_with(ui, "Transaction", |ui| {
                    transaction_id_in_block(ui, txid, block.as_deref());
                }),
                ExplorerPage::Protocol(protocol) => kv_with(ui, "Protocol", |ui| {
                    protocol_link(ui, *protocol);
                }),
                ExplorerPage::Home | ExplorerPage::Lookup(_) => {}
            }
        }
    });
    if !any {
        placeholder(ui, "Pages you open show up here.");
    }
}

/// A protocol's name as a link to its transactions page.
fn protocol_link(ui: &mut Ui, protocol: TransactionProtocol) {
    if ui
        .link(protocol.label())
        .on_hover_text("Its transactions")
        .clicked()
    {
        open_page(ui.ctx(), ExplorerPage::Protocol(protocol));
    }
}

// --- Protocol ---

/// A protocol's page: its indexed transactions, newest first, more on request.
fn protocol_page(ui: &mut Ui, data: &ProtocolPageData, cmd_tx: &CommandSender) {
    card(
        ui,
        &format!("{} transactions", data.protocol.label()),
        |ui| protocol_transactions(ui, data, cmd_tx),
    );
}

/// The table of a protocol page (also the info pane's): the transactions loaded so far
/// and a "Load older" button while the index has more.
pub(super) fn protocol_transactions(ui: &mut Ui, data: &ProtocolPageData, cmd_tx: &CommandSender) {
    let rows = &data.page.items;
    if rows.is_empty() {
        placeholder(
            ui,
            &format!(
                "No {} transactions in the indexed window",
                data.protocol.label()
            ),
        );
    } else {
        ui.push_id("protocol_txs", |ui| {
            let row_height = table_row_height(ui);
            let table = page_table(ui, TABLE_MAX_HEIGHT)
                .column(Column::remainder().at_least(140.0))
                .column(Column::auto().at_least(80.0))
                .column(Column::auto().at_least(60.0))
                .column(Column::auto().at_least(120.0))
                .column(Column::auto().at_least(80.0))
                .column(Column::remainder().at_least(140.0));
            table_header(
                table,
                &[
                    "Transaction",
                    "When",
                    "In → Out",
                    "Amount (KAS)",
                    "Fee (KAS)",
                    "To",
                ],
            )
            .body(|body| {
                table_rows(body, row_height, rows.len(), |row| {
                    let tx = &rows[row.index()];
                    row.col(|ui| {
                        transaction_id(ui, &tx.txid);
                    });
                    row.col(|ui| {
                        ui.label(
                            format_duration(std::time::Duration::from_millis(
                                now_ms().saturating_sub(tx.time_ms),
                            )) + " ago",
                        )
                        .on_hover_text(when(tx.time_ms));
                    });
                    row.col(|ui| {
                        ui.label(format!("{} → {}", tx.input_count, tx.output_count));
                    });
                    row.col(|ui| {
                        ui.label(format_kas(tx.output_total as f64, 8));
                    });
                    row.col(|ui| {
                        ui.label(or_dash(tx.fee, |f| format_kas(f as f64, 8)));
                    });
                    row.col(|ui| match &tx.recipient {
                        Some(addr) => address_widget(ui, addr),
                        None => {
                            ui.label("—");
                        }
                    });
                });
            });
        });
    }
    if let Some(error) = &data.error {
        ui.label(RichText::new(error).color(theme::ERROR));
    }
    if let Some(next) = data.page.next {
        ui.horizontal(|ui| {
            if data.loading_more {
                ui.spinner();
            } else if ui.button("Load older").clicked() {
                let _ = cmd_tx.send(UiCommand::ProtocolPage {
                    protocol: data.protocol,
                    before: next,
                });
            }
        });
    }
}

// --- Block ---

fn block_page(ui: &mut Ui, app: &App, view: &BlockView) {
    card(ui, "Block", |ui| block_overview(ui, app, view));
    ui.add_space(CARD_GAP);

    weighted_columns(ui, [1.0, 1.0], 360.0, |[left, right]| {
        card(
            left,
            &format!(
                "Parents ({}, {} levels)",
                view.parents.len(),
                view.parent_levels
            ),
            |ui| hash_list(ui, &view.parents, "No parents (genesis)"),
        );
        card(
            right,
            &format!("Children ({})", view.children.len()),
            |ui| hash_list(ui, &view.children, "No children known yet"),
        );
    });
    ui.add_space(CARD_GAP);
    weighted_columns(ui, [1.0, 1.0], 360.0, |[left, right]| {
        card(
            left,
            &format!("Merge set blues ({})", view.merge_set_blues.len()),
            |ui| hash_list(ui, &view.merge_set_blues, "None"),
        );
        card(
            right,
            &format!("Merge set reds ({})", view.merge_set_reds.len()),
            |ui| hash_list(ui, &view.merge_set_reds, "None"),
        );
    });
    ui.add_space(CARD_GAP);
    card(
        ui,
        &format!("Transactions ({})", view.transactions.len()),
        |ui| block_transactions(ui, app, view),
    );
}

/// The block's core: hash, header fields, DAG standing (chain
/// block, color, confirmations, reward, merging block, selected parent), miner and
/// merkle roots. The page's first card; the info pane shows it too.
pub(super) fn block_overview(ui: &mut Ui, app: &App, view: &BlockView) {
    {
        kv_grid(ui, "block_ids", |ui| {
            kv_with(ui, "Hash", |ui| copy_value(ui, &view.hash, "Copy hash"));
        });
        ui.add_space(6.0);
        kv_columns(ui, 320.0, |[left, right]| {
            subheader(left, "Header");
            kv_grid(left, "block_header", |ui| {
                kv(ui, "Timestamp", when(view.timestamp_ms));
                kv(ui, "DAA score", format_number(view.daa_score));
                kv(ui, "Blue score", format_number(view.blue_score));
                kv_with(ui, "Blue work", |ui| {
                    copy_value(ui, &view.blue_work, "Copy blue work");
                });
                kv(
                    ui,
                    "Difficulty",
                    or_dash(view.difficulty, |d| format_number(d as u64)),
                );
                kv(ui, "Bits", format!("{:#010x}", view.bits));
                kv(ui, "Nonce", format!("{:#018x}", view.nonce));
                kv(ui, "Version", view.version.to_string());
            });
            subheader(right, "DAG standing");
            kv_grid(right, "block_dag", |ui| {
                kv(
                    ui,
                    "Chain block",
                    or_dash(view.is_chain_block, |c| yes_no(c).to_string()),
                );
                let reward = view.reward.as_ref();
                kv_with(ui, "Color", |ui| match reward {
                    Some(r) => {
                        let color = match r.color {
                            x4kas_core::rpc::types::BlockColor::Blue => theme::ACCENT_BRIGHT,
                            x4kas_core::rpc::types::BlockColor::Red => theme::ERROR,
                            x4kas_core::rpc::types::BlockColor::Unknown => theme::TEXT_DIM,
                        };
                        ui.label(RichText::new(r.color.label()).color(color));
                    }
                    None => {
                        ui.label("—");
                    }
                });
                // Live from the sink's blue score (the node's figure is from load time).
                let confirmations = reward.and_then(|r| r.confirmations).map(|at_load| {
                    app.node
                        .sink_blue_score
                        .map_or(at_load, |sink| sink.saturating_sub(view.blue_score))
                });
                kv(ui, "Confirmations", or_dash(confirmations, format_number));
                kv(ui, "Reward", or_dash(reward.and_then(|r| r.reward), kas));
                hash_row(
                    ui,
                    "Merged by",
                    reward.and_then(|r| r.merging_chain_block.as_deref()),
                );
                hash_row(ui, "Selected parent", view.selected_parent.as_deref());
                hash_row(ui, "Pruning point", Some(&view.pruning_point));
                kv(
                    ui,
                    "Transactions",
                    format!(
                        "{} ({} accepted per the index)",
                        view.transactions.len(),
                        view.accepted_count()
                    ),
                );
            });
        });
        ui.add_space(6.0);
        subheader(ui, "Miner and commitments");
        kv_grid(ui, "block_miner", |ui| {
            match &view.miner {
                Some(miner) => {
                    kv_with(ui, "Miner", |ui| match &miner.address {
                        Some(addr) => address_widget(ui, addr),
                        None => {
                            ui.label("—");
                        }
                    });
                    let software = match (&miner.node_version, &miner.tag) {
                        (Some(v), Some(tag)) => format!("{v} / {tag}"),
                        (Some(v), None) => v.clone(),
                        (None, Some(tag)) => tag.clone(),
                        (None, None) => "—".to_string(),
                    };
                    kv(ui, "Miner software", software);
                }
                None => kv(ui, "Miner", "— (header only)"),
            }
            kv_with(ui, "Hash merkle root", |ui| {
                copy_value(ui, &view.hash_merkle_root, "Copy");
            });
            kv_with(ui, "Accepted ID merkle root", |ui| {
                copy_value(ui, &view.accepted_id_merkle_root, "Copy");
            });
            kv_with(ui, "UTXO commitment", |ui| {
                copy_value(ui, &view.utxo_commitment, "Copy");
            });
        });
    }
    // The export asked for from the action bar, where the block is.
    if let Some(status) = app
        .address
        .export
        .of(&ExportOrigin::Block(view.hash.clone()))
    {
        ui.add_space(4.0);
        address::export_status(ui, status);
    }
}

/// A [`kv`] row with a [`block_hash`], or a dash as tall as one until there is a hash.
fn hash_row(ui: &mut Ui, label: &str, hash: Option<&str>) {
    kv_with(ui, label, |ui| match hash {
        Some(hash) => {
            block_hash(ui, hash, false);
        }
        None => {
            ui.set_min_height(ui.spacing().interact_size.y);
            ui.label("—");
        }
    });
}

/// A card's list of block hashes as numbered striped rows.
fn hash_list(ui: &mut Ui, hashes: &[String], empty: &str) {
    if hashes.is_empty() {
        placeholder(ui, empty);
        return;
    }
    link_table(ui, empty, "Block", hashes, HASH_LIST_HEIGHT, |ui, hash| {
        block_hash(ui, hash, false);
    });
}

/// The block's transactions table (acceptance and fees from the index).
pub(super) fn block_transactions(ui: &mut Ui, app: &App, view: &BlockView) {
    if view.transactions.is_empty() {
        placeholder(
            ui,
            if view.is_header_only {
                "Header only: the node pruned this block's transactions."
            } else {
                "No transactions"
            },
        );
        return;
    }
    let indexed = app.connection.is_direct();
    ui.push_id("block_txs", |ui| {
        let row_height = table_row_height(ui);
        let table = page_table(ui, TABLE_MAX_HEIGHT)
            .column(Column::remainder().at_least(140.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(60.0))
            .column(Column::auto().at_least(120.0))
            .column(Column::auto().at_least(80.0))
            .column(Column::remainder().at_least(140.0))
            .column(Column::auto().at_least(70.0));
        table_header(
            table,
            &[
                "Transaction",
                "Type",
                "In → Out",
                "Amount (KAS)",
                "Fee (KAS)",
                "To",
                "Accepted",
            ],
        )
        .body(|body| {
            table_rows(body, row_height, view.transactions.len(), |row| {
                let tx = &view.transactions[row.index()];
                row.col(|ui| {
                    transaction_id_in_block(ui, &tx.txid, Some(&view.hash));
                });
                row.col(|ui| {
                    ui.label(tx_type(tx.is_coinbase, tx.protocol));
                });
                row.col(|ui| {
                    ui.label(format!("{} → {}", tx.input_count, tx.output_count));
                });
                row.col(|ui| {
                    ui.label(format_kas(tx.output_total as f64, 8));
                });
                row.col(|ui| {
                    ui.label(or_dash(tx.accepted.as_ref().and_then(|a| a.fee), |f| {
                        format_kas(f as f64, 8)
                    }));
                });
                row.col(|ui| match &tx.recipient {
                    Some(addr) => address_widget(ui, addr),
                    None => {
                        ui.label("—");
                    }
                });
                row.col(|ui| match &tx.accepted {
                    Some(accepted) => {
                        ui.label(RichText::new("✓").color(theme::OK))
                            .on_hover_text(format!("Accepted by {}", accepted.block));
                    }
                    None if indexed => {
                        ui.label(RichText::new("—").weak())
                            .on_hover_text("Not accepted within the indexed window");
                    }
                    None => {
                        ui.label(RichText::new("?").weak())
                            .on_hover_text("Acceptance needs the address index (a direct node)");
                    }
                });
            });
        });
    });
}

fn tx_type(
    is_coinbase: bool,
    protocol: Option<x4kas_core::tx_inspect::TransactionProtocol>,
) -> String {
    if is_coinbase {
        "coinbase".to_string()
    } else {
        protocol.map_or_else(|| "standard".to_string(), |p| p.label().to_string())
    }
}

// --- Transaction ---

fn tx_page(ui: &mut Ui, app: &App, view: &TxView) {
    card(ui, "Transaction", |ui| tx_overview(ui, app, view));
    ui.add_space(CARD_GAP);
    weighted_columns(ui, [1.0, 1.0], 400.0, |[left, right]| {
        card(left, &format!("Inputs ({})", view.inputs.len()), |ui| {
            tx_inputs(ui, view)
        });
        card(right, &format!("Outputs ({})", view.outputs.len()), |ui| {
            tx_outputs(ui, view)
        });
    });
}

/// The transaction's core: id, status and accepting block,
/// confirmations, type, fee, mass, totals, version, lock time, subnetwork and payload.
/// The page's first card; the info pane shows it too.
pub(super) fn tx_overview(ui: &mut Ui, app: &App, view: &TxView) {
    {
        kv_grid(ui, "tx_ids", |ui| {
            kv_with(ui, "Transaction id", |ui| {
                copy_value(ui, &view.txid, "Copy transaction id");
            });
        });
        ui.add_space(6.0);
        kv_columns(ui, 320.0, |[left, right]| {
            subheader(left, "Status");
            kv_grid(left, "tx_status", |ui| {
                let (status, color) = match &view.status {
                    TxStatus::Accepted { .. } => ("Accepted", theme::OK),
                    TxStatus::Mempool { is_orphan: false } => ("In the mempool", theme::WARN),
                    TxStatus::Mempool { is_orphan: true } => {
                        ("In the mempool (orphan)", theme::WARN)
                    }
                    TxStatus::InBlock { .. } => ("In a block, not known accepted", theme::WARN),
                };
                kv(ui, "Status", RichText::new(status).color(color));
                match &view.status {
                    TxStatus::Accepted {
                        block,
                        daa_score,
                        time_ms,
                    } => {
                        hash_row(ui, "Accepting block", Some(block));
                        kv(ui, "Accepted at", when(*time_ms));
                        kv(ui, "DAA score", format_number(*daa_score));
                        let tip = app.node.server_info.as_ref().map(|s| s.virtual_daa_score);
                        kv_with(ui, "Confirmations", |ui| {
                            ui.label(or_dash(tip, |tip| {
                                format_number(tip.saturating_sub(*daa_score))
                            }))
                            .on_hover_text(
                                "DAA score of the virtual block minus the accepting block's",
                            );
                        });
                    }
                    TxStatus::Mempool { .. } => {
                        kv(ui, "Block", "— (waiting to be mined)");
                    }
                    TxStatus::InBlock { block, time_ms } => {
                        hash_row(ui, "Block", Some(block));
                        kv(ui, "Block time", when(*time_ms));
                    }
                }
                kv(ui, "Type", tx_type(view.is_coinbase, view.protocol));
                kv(
                    ui,
                    "Fee",
                    or_dash(view.fee, |f| {
                        format!("{} ({} sompi)", kas(f), format_number(f))
                    }),
                );
                kv(ui, "Mass", format_number(view.mass));
            });
            subheader(right, "Details");
            kv_grid(right, "tx_amounts", |ui| {
                kv(
                    ui,
                    "Inputs",
                    format!(
                        "{} ({})",
                        view.inputs.len(),
                        or_dash(view.input_total(), kas)
                    ),
                );
                kv(
                    ui,
                    "Outputs",
                    format!("{} ({})", view.outputs.len(), kas(view.output_total())),
                );
                kv(ui, "Version", or_dash(view.version, |v| v.to_string()));
                kv(ui, "Lock time", or_dash(view.lock_time, format_number));
                kv_with(ui, "Subnetwork", |ui| match &view.subnetwork_id {
                    Some(id) => copy_value(ui, id, "Copy subnetwork id"),
                    None => {
                        ui.label("—");
                    }
                });
                kv_with(ui, "Payload", |ui| match &view.payload {
                    Some(payload) if payload.is_empty() => {
                        ui.label("empty");
                    }
                    Some(payload) => {
                        // A payload may be a quarter of a megabyte: show its start, copy
                        // all of it.
                        let preview = &payload[..payload.len().min(PAYLOAD_PREVIEW)];
                        match view.payload_text() {
                            Some(text) => {
                                let shown: String = text.chars().take(PAYLOAD_PREVIEW).collect();
                                copy_value_of(ui, &shown, &text, "Copy payload");
                            }
                            None => {
                                let hex = |bytes: &[u8]| -> String {
                                    const DIGITS: &[u8; 16] = b"0123456789abcdef";
                                    let mut s = String::with_capacity(bytes.len() * 2);
                                    for b in bytes {
                                        s.push(DIGITS[(b >> 4) as usize] as char);
                                        s.push(DIGITS[(b & 0xf) as usize] as char);
                                    }
                                    s
                                };
                                copy_value_of(
                                    ui,
                                    &hex(preview),
                                    &hex(payload),
                                    "Copy payload (hex)",
                                );
                            }
                        }
                        let total = view.payload_len.unwrap_or(payload.len());
                        if total > PAYLOAD_PREVIEW || view.payload_len.is_some() {
                            let note = match view.payload_len {
                                Some(len) => format!(
                                    "({} of {} bytes)",
                                    format_number(payload.len() as u64),
                                    format_number(len as u64)
                                ),
                                None => format!("({} bytes)", format_number(total as u64)),
                            };
                            ui.label(RichText::new(note).weak());
                        }
                    }
                    None => {
                        ui.label(RichText::new("— (not kept by the index)").weak());
                    }
                });
            });
        });
    }
}

/// The inputs table: spent outpoint, address and amount (resolved from the index).
pub(super) fn tx_inputs(ui: &mut Ui, view: &TxView) {
    if view.is_coinbase {
        placeholder(ui, "Coinbase: no inputs, the reward is newly minted.");
        return;
    }
    if view.inputs.is_empty() {
        placeholder(ui, "No inputs");
        return;
    }
    ui.push_id("tx_inputs", |ui| {
        let row_height = table_row_height(ui);
        let table = page_table(ui, TABLE_MAX_HEIGHT)
            .column(Column::auto().at_least(24.0))
            .column(Column::remainder().at_least(120.0))
            .column(Column::remainder().at_least(120.0))
            .column(Column::auto().at_least(100.0));
        table_header(table, &["#", "Spends output", "Address", "Amount (KAS)"]).body(|body| {
            table_rows(body, row_height, view.inputs.len(), |row| {
                let i = row.index();
                let input = &view.inputs[i];
                row.col(|ui| {
                    ui.label(RichText::new((i + 1).to_string()).weak());
                });
                row.col(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    transaction_id(ui, &input.prev_txid);
                    ui.label(RichText::new(format!(":{}", input.prev_index)).weak());
                });
                row.col(|ui| match &input.address {
                    Some(addr) => address_widget(ui, addr),
                    None => {
                        ui.label(RichText::new("—").weak())
                            .on_hover_text("The spent output isn't in the index");
                    }
                });
                row.col(|ui| {
                    ui.label(or_dash(input.amount, |a| format_kas(a as f64, 8)));
                });
            });
        });
    });
}

/// The outputs table: address, amount and a change or script-class note.
pub(super) fn tx_outputs(ui: &mut Ui, view: &TxView) {
    if view.outputs.is_empty() {
        placeholder(ui, "No outputs");
        return;
    }
    ui.push_id("tx_outputs", |ui| {
        let row_height = table_row_height(ui);
        let table = page_table(ui, TABLE_MAX_HEIGHT)
            .column(Column::auto().at_least(24.0))
            .column(Column::remainder().at_least(160.0))
            .column(Column::auto().at_least(100.0))
            .column(Column::auto().at_least(70.0));
        table_header(table, &["#", "Address", "Amount (KAS)", "Note"]).body(|body| {
            table_rows(body, row_height, view.outputs.len(), |row| {
                let i = row.index();
                let output = &view.outputs[i];
                row.col(|ui| {
                    ui.label(RichText::new((i + 1).to_string()).weak());
                });
                row.col(|ui| match &output.address {
                    Some(addr) => address_widget(ui, addr),
                    None => {
                        ui.label(RichText::new("non-standard script").weak());
                    }
                });
                row.col(|ui| {
                    ui.label(format_kas(output.amount as f64, 8));
                });
                row.col(|ui| {
                    if output.change >= CHANGE_THRESHOLD {
                        ui.label(RichText::new("change?").color(theme::WARN))
                            .on_hover_text(format!(
                                "Likely the sender's change ({}% by the index's heuristics)",
                                output.change
                            ));
                    } else if let Some(class) = output.script_class {
                        ui.label(RichText::new(class).weak());
                    }
                });
            });
        });
    });
}
