//! Main window: Object Explorer sidebar + document tabs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use super::explorer::Explorer;
use super::tabs::{PodAction, Tabs};
use super::{Ctx, glib_escape};
use crate::config::{self, Config};
use crate::podman::{self, PodState};
use crate::{driver, runtime};

pub struct Window {
    pub window: adw::ApplicationWindow,
    pub(super) split: adw::OverlaySplitView,
    toasts: adw::ToastOverlay,
    pub explorer: Rc<Explorer>,
    pub tabs: Rc<Tabs>,
    state: RefCell<State>,
    css_user: gtk::CssProvider,
}

#[derive(Default)]
struct State {
    cfg: Option<Config>,
    ctxs: Vec<Rc<Ctx>>,
    /// Last state per connection, to notice a pod coming up.
    conn_states: HashMap<String, PodState>,
    poll: Option<glib::SourceId>,
}

impl Window {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let toasts = adw::ToastOverlay::new();

        // Pod start/stop needs the window (for the refresh afterwards), which
        // does not exist yet: route it through a cell filled in below.
        let pod_target: Rc<RefCell<std::rc::Weak<Window>>> = Rc::default();
        let pod_action: PodAction = {
            let target = pod_target.clone();
            Rc::new(move |ctx, action| {
                if let Some(w) = target.borrow().upgrade() {
                    w.pod_action(ctx, action);
                }
            })
        };
        let tabs = Tabs::new(pod_action.clone());
        let explorer = Explorer::new(tabs.clone(), pod_action);

        // ── sidebar ──
        let menu = gio::Menu::new();
        menu.append(Some("Add Connection…"), Some("win.add-connection"));
        menu.append(Some("Reload Configuration"), Some("win.reload"));
        menu.append(Some("Edit config.toml"), Some("win.edit-config"));
        menu.append(
            Some("Open Configuration Folder"),
            Some("win.open-config-dir"),
        );
        menu.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
        menu.append(Some("About DB Deck"), Some("win.about"));
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .tooltip_text("Menu")
            .build();
        let side_header = adw::HeaderBar::builder()
            .title_widget(&adw::WindowTitle::new("DB Deck", "Object Explorer"))
            .build();
        side_header.pack_end(&menu_button);
        // On narrow windows the sidebar can cover everything: a way back out.
        let sidebar_hide = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text("Hide Object Explorer (F9)")
            .action_name("win.toggle-sidebar")
            .visible(false)
            .build();
        side_header.pack_start(&sidebar_hide);
        let refresh = super::icon_button("view-refresh-symbolic", "Check pod status");
        side_header.pack_start(&refresh);
        let add_conn = super::icon_button("list-add-symbolic", "Add connection");
        add_conn.set_action_name(Some("win.add-connection"));
        side_header.pack_start(&add_conn);
        let side_toolbar = adw::ToolbarView::new();
        side_toolbar.add_top_bar(&side_header);
        side_toolbar.set_content(Some(&explorer.widget));

        // ── content: tabs ──
        let status = adw::StatusPage::builder()
            .icon_name("drive-harddisk-symbolic")
            .title("No Tabs Open")
            .description(
                "Double-click a table in the Object Explorer, right-click an object for its menu,\n\
                 or press Ctrl+N for a new query.",
            )
            .build();
        let stack = gtk::Stack::new();
        stack.add_named(&status, Some("empty"));
        stack.add_named(&tabs.view, Some("tabs"));
        let title = adw::WindowTitle::new("DB Deck", "");
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        let new_query = super::icon_button("tab-new-symbolic", "New query (Ctrl+N)");
        new_query.set_action_name(Some("win.new-query"));
        // Shows / hides the Object Explorer, as in Files (F9).
        let sidebar_toggle = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text("Show Object Explorer (F9)")
            .action_name("win.toggle-sidebar")
            .build();
        header.pack_start(&sidebar_toggle);
        header.pack_start(&new_query);
        let tab_bar = adw::TabBar::builder()
            .view(&tabs.view)
            .autohide(false)
            .build();
        let content_toolbar = adw::ToolbarView::new();
        content_toolbar.add_top_bar(&header);
        content_toolbar.add_top_bar(&tab_bar);
        content_toolbar.set_content(Some(&stack));

        {
            let (stack, tab_bar, title, tabs_w) = (
                stack.clone(),
                tab_bar.clone(),
                title.clone(),
                Rc::downgrade(&tabs),
            );
            let update = move |view: &adw::TabView| {
                let empty = view.n_pages() == 0;
                stack.set_visible_child_name(if empty { "empty" } else { "tabs" });
                tab_bar.set_visible(!empty);
                // Deferred: the tab is registered right after the view signals the new page.
                let (title, tabs_w) = (title.clone(), tabs_w.clone());
                glib::idle_add_local_once(move || {
                    let sub = tabs_w
                        .upgrade()
                        .and_then(|t| t.current_ctx())
                        .map(|c| format!("{} · {}", c.conn.name, c.conn.address()))
                        .unwrap_or_default();
                    title.set_subtitle(&glib_escape(&sub));
                });
            };
            update(&tabs.view);
            let u = update.clone();
            tabs.view.connect_n_pages_notify(move |v| u(v));
            tabs.view.connect_selected_page_notify(move |v| update(v));
        }

        let split = adw::OverlaySplitView::builder()
            .sidebar(&side_toolbar)
            .content(&content_toolbar)
            .min_sidebar_width(260.0)
            .max_sidebar_width(420.0)
            .sidebar_width_fraction(0.28)
            .build();
        toasts.set_child(Some(&split));
        split
            .bind_property("collapsed", &sidebar_hide, "visible")
            .sync_create()
            .build();

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("DB Deck")
            .default_width(1280)
            .default_height(820)
            .width_request(360)
            .height_request(400)
            .content(&toasts)
            .build();
        let bp = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            720.0,
            adw::LengthUnit::Sp,
        ));
        // Narrow: the sidebar slides over the tabs, hidden until toggled.
        bp.add_setter(&split, "collapsed", Some(&true.to_value()));
        bp.add_setter(&split, "show-sidebar", Some(&false.to_value()));
        window.add_breakpoint(bp);

        let css_user = gtk::CssProvider::new();
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &css_user,
                gtk::STYLE_PROVIDER_PRIORITY_USER,
            );
        }

        let this = Rc::new(Self {
            window,
            split,
            toasts,
            explorer,
            tabs,
            state: RefCell::new(State::default()),
            css_user,
        });
        pod_target.replace(Rc::downgrade(&this));

        // On narrow windows, opening a tab hides the sidebar over it.
        {
            let split = this.split.clone();
            this.tabs.view.connect_selected_page_notify(move |v| {
                if v.selected_page().is_some() && split.is_collapsed() {
                    split.set_show_sidebar(false);
                }
            });
        }

        this.install_actions();
        let t = this.clone();
        refresh.connect_clicked(move |_| t.poll_pods());
        this.load_config();
        this
    }

    fn install_actions(self: &Rc<Self>) {
        let add = |name: &str, f: Box<dyn Fn()>| {
            let a = gio::SimpleAction::new(name, None);
            a.connect_activate(move |_, _| f());
            self.window.add_action(&a);
        };
        let t = self.clone();
        add("reload", Box::new(move || t.load_config()));
        let t = self.clone();
        add(
            "edit-config",
            Box::new(move || t.launch(config::config_path(), false)),
        );
        let t = self.clone();
        add(
            "open-config-dir",
            Box::new(move || t.launch(config::config_path(), true)),
        );
        let t = self.clone();
        add("about", Box::new(move || t.about()));
        let t = self.clone();
        add("shortcuts", Box::new(move || t.shortcuts()));
        let t = self.clone();
        add("new-query", Box::new(move || t.new_query()));
        let t = self.clone();
        add("close-tab", Box::new(move || t.tabs.close_current()));
        let t = self.clone();
        add("add-connection", Box::new(move || t.add_connection()));
        let remove = gio::SimpleAction::new("remove-connection", Some(glib::VariantTy::STRING));
        let t = self.clone();
        remove.connect_activate(move |_, v| {
            if let Some(id) = v.and_then(|v| v.str()) {
                t.confirm_remove_connection(id);
            }
        });
        self.window.add_action(&remove);
        let edit = gio::SimpleAction::new("edit-connection", Some(glib::VariantTy::STRING));
        let t = self.clone();
        edit.connect_activate(move |_, v| {
            if let Some(id) = v.and_then(|v| v.str()) {
                t.edit_connection(id);
            }
        });
        self.window.add_action(&edit);
        self.window
            .add_action(&gio::PropertyAction::new("toggle-sidebar", &self.split, "show-sidebar"));
        if let Some(app) = self.window.application() {
            app.set_accels_for_action("win.reload", &["<Ctrl>r"]);
            app.set_accels_for_action("win.toggle-sidebar", &["F9"]);
            app.set_accels_for_action("win.new-query", &["<Ctrl>n", "<Ctrl>t"]);
            app.set_accels_for_action("win.close-tab", &["<Ctrl>w"]);
            app.set_accels_for_action("window.close", &["<Ctrl>q"]);
        }
    }

    /// New Query tab for the node selected in the tree, else the current tab's connection.
    fn new_query(&self) {
        if let Some(ti) = self.explorer.selected() {
            let db = ti.ctx.driver.context_of(&ti.node.path);
            self.tabs.open_query(&ti.ctx, db, "", false, None);
            return;
        }
        let ctx = self
            .tabs
            .current_ctx()
            .or_else(|| self.state.borrow().ctxs.first().cloned());
        match ctx {
            Some(ctx) => {
                self.tabs.open_query(&ctx, None, "", false, None);
            }
            None => self
                .toasts
                .add_toast(adw::Toast::new("There are no connections in config.toml")),
        }
    }

    fn add_connection(self: &Rc<Self>) {
        let existing = self
            .state
            .borrow()
            .ctxs
            .iter()
            .map(|c| c.conn.id.clone())
            .collect();
        let weak = Rc::downgrade(self);
        super::conn_dialog::present(
            &self.window,
            super::conn_dialog::Mode::Add,
            existing,
            Rc::new(move |id| {
                let Some(t) = weak.upgrade() else { return };
                t.reload(false);
                t.explorer.reveal(&id, &[]);
                t.toasts.add_toast(adw::Toast::new(&glib_escape(&format!(
                    "Connection '{id}' added to config.toml"
                ))));
            }),
        );
    }

    /// Edit form for a connection, prefilled from config.toml (raw `${VAR}` values).
    fn edit_connection(self: &Rc<Self>, id: &str) {
        let fields = match config::connection_fields(id) {
            Ok(f) => f,
            Err(e) => {
                self.toasts
                    .add_toast(adw::Toast::new(&glib_escape(&format!("{e:#}"))));
                return;
            }
        };
        let existing = self
            .state
            .borrow()
            .ctxs
            .iter()
            .map(|c| c.conn.id.clone())
            .collect();
        let weak = Rc::downgrade(self);
        super::conn_dialog::present(
            &self.window,
            super::conn_dialog::Mode::Edit(Box::new(fields)),
            existing,
            Rc::new(move |id| {
                let Some(t) = weak.upgrade() else { return };
                t.reload(false);
                t.explorer.reveal(&id, &[]);
                t.toasts.add_toast(adw::Toast::new(&glib_escape(&format!(
                    "Connection '{id}' updated"
                ))));
            }),
        );
    }

    /// Ask, then remove the connection from config.toml and close its tabs.
    fn confirm_remove_connection(self: &Rc<Self>, id: &str) {
        let name = self
            .state
            .borrow()
            .ctxs
            .iter()
            .find(|c| c.conn.id == id)
            .map(|c| c.conn.name.clone())
            .unwrap_or_else(|| id.to_string());
        let dialog = adw::AlertDialog::new(
            Some(&format!("Remove connection \u{201c}{name}\u{201d}?")),
            Some(&format!(
                "The [[connection]] entry id = \"{id}\" and its actions are removed from \
                 config.toml, and its tabs are closed. The previous version is kept in config.toml.bak.\n\n\
                 Databases, data and Podman pods are not touched."
            )),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("remove", "Remove");
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let (t, id) = (self.clone(), id.to_string());
        dialog.connect_response(None, move |_, r| {
            if r != "remove" {
                return;
            }
            match config::remove_connection(&id) {
                Ok(()) => {
                    t.tabs.close_connection(&id);
                    t.reload(false);
                    t.toasts.add_toast(adw::Toast::new(&glib_escape(&format!(
                        "Connection \u{201c}{name}\u{201d} removed from config.toml"
                    ))));
                }
                Err(e) => {
                    let toast = adw::Toast::new(&glib_escape(&format!("Could not remove: {e:#}")));
                    toast.set_timeout(8);
                    t.toasts.add_toast(toast);
                }
            }
        });
        dialog.present(Some(&self.window));
    }

    fn launch(&self, path: std::path::PathBuf, folder: bool) {
        let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&path)));
        let toasts = self.toasts.clone();
        let done = move |r: Result<(), glib::Error>| {
            if let Err(e) = r {
                toasts.add_toast(adw::Toast::new(&glib_escape(&format!(
                    "Could not open: {e}"
                ))));
            }
        };
        if folder {
            launcher.open_containing_folder(Some(&self.window), gio::Cancellable::NONE, done);
        } else {
            launcher.launch(Some(&self.window), gio::Cancellable::NONE, done);
        }
    }

    fn about(&self) {
        let about = adw::AboutDialog::builder()
            .application_name("DB Deck")
            .application_icon("drive-harddisk-symbolic")
            .version(env!("CARGO_PKG_VERSION"))
            .comments("Manage local databases in Podman pods: PostgreSQL, SQL Server, MongoDB, Redis, Kafka.")
            .license_type(gtk::License::MitX11)
            .build();
        about.present(Some(&self.window));
    }

    fn shortcuts(&self) {
        let rows = [
            (
                "Ctrl+N / Ctrl+T",
                "New query (for the selected connection/database)",
            ),
            ("Ctrl+Enter / F5", "Run the query (or the selected text)"),
            ("Ctrl+W", "Close tab"),
            ("Ctrl+Tab / Ctrl+PgUp/PgDn", "Switch tabs"),
            (
                "Enter / double-click",
                "Open a table (Select Top N) or expand/collapse a node",
            ),
            (
                "Right-click / Menu / Shift+F10",
                "Object menu: scripts, properties, refresh, pod",
            ),
            ("F5 in the tree", "Refresh the selected node"),
            ("F9", "Show or hide the Object Explorer"),
            ("Ctrl+R", "Reload config.toml and style.css"),
            ("Ctrl+Q", "Quit"),
        ];
        let group = adw::PreferencesGroup::new();
        for (keys, what) in rows {
            let row = adw::ActionRow::builder().title(what).build();
            let k = gtk::Label::new(Some(keys));
            k.add_css_class("dim-label");
            row.add_suffix(&k);
            group.add(&row);
        }
        let page = adw::PreferencesPage::new();
        page.add(&group);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        toolbar.set_content(Some(&page));
        let dialog = adw::Dialog::builder()
            .title("Keyboard Shortcuts")
            .content_width(560)
            .content_height(520)
            .child(&toolbar)
            .build();
        dialog.present(Some(&self.window));
    }

    /// (Re)load config.toml and the user stylesheet, rebuilding the tree.
    /// Open tabs keep working with the connection settings they were opened with.
    pub fn load_config(self: &Rc<Self>) {
        self.reload(true);
    }

    /// `announce`: show "Configuration reloaded" (callers with their own message pass false).
    fn reload(self: &Rc<Self>, announce: bool) {
        let css_path = config::user_css_path();
        if css_path.exists() {
            self.css_user.load_from_path(&css_path);
        } else {
            self.css_user.load_from_string("");
        }

        let reloading = self.state.borrow().cfg.is_some();
        let (cfg, warnings) = match config::load() {
            Ok(v) => v,
            Err(e) => {
                let msg = format!("Invalid configuration: {e:#}");
                eprintln!("dbdeck: {msg}");
                let dialog = adw::AlertDialog::new(Some("Could not load config.toml"), Some(&msg));
                dialog.add_response("ok", "Close");
                dialog.present(Some(&self.window));
                return;
            }
        };
        for w in &warnings {
            eprintln!("dbdeck: {w}");
            let t = adw::Toast::new(&glib_escape(w));
            t.set_timeout(6);
            self.toasts.add_toast(t);
        }

        let ctxs: Vec<Rc<Ctx>> = cfg
            .connections
            .iter()
            .map(|conn| {
                Rc::new(Ctx {
                    driver: driver::create(conn, &cfg.ui),
                    conn: conn.clone(),
                    ui: cfg.ui.clone(),
                    toasts: self.toasts.clone(),
                })
            })
            .collect();
        self.explorer.set_connections(&ctxs);

        let mut state = self.state.borrow_mut();
        if let Some(id) = state.poll.take() {
            id.remove();
        }
        let weak = Rc::downgrade(self);
        state.poll = Some(glib::timeout_add_seconds_local(
            cfg.ui.poll_seconds.max(1),
            move || {
                let Some(t) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                t.poll_pods();
                glib::ControlFlow::Continue
            },
        ));
        state.ctxs = ctxs;
        state.cfg = Some(cfg);
        drop(state);

        self.poll_pods();
        if announce && reloading && warnings.is_empty() {
            self.toasts
                .add_toast(adw::Toast::new("Configuration reloaded"));
        }
    }

    /// `podman pod <action>` for a connection, shared by the tree menu, banners and Maintenance.
    fn pod_action(self: &Rc<Self>, ctx: Rc<Ctx>, action: &'static str) {
        let Some(pod) = ctx.conn.pod.clone() else {
            ctx.toast("This connection has no `pod` in config.toml");
            return;
        };
        let driver = ctx.driver.clone();
        ctx.toast(format!("podman pod {action} {pod}…"));
        let weak = Rc::downgrade(self);
        runtime::spawn(
            async move {
                let r = podman::pod_action(pod, action).await;
                // Old connections are dead after a stop/restart.
                driver.disconnect().await;
                r
            },
            move |r| {
                match r {
                    Ok(()) => ctx.toast(format!("Pod {}: {action} done", ctx.conn.name)),
                    Err(e) => ctx.error(&e),
                }
                if let Some(t) = weak.upgrade() {
                    t.poll_pods();
                }
            },
        );
    }

    /// Ask podman for pod states and update the tree dots, tab banners and Maintenance tabs.
    pub fn poll_pods(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        runtime::spawn(podman::pod_states(), move |res| {
            let Some(t) = weak.upgrade() else { return };
            let pods = match res {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("dbdeck: {e:#}");
                    HashMap::new()
                }
            };
            let failed = pods.is_empty();
            let ctxs = t.state.borrow().ctxs.clone();
            for ctx in &ctxs {
                let Some(pod) = &ctx.conn.pod else { continue };
                let st = pods.get(pod).copied().unwrap_or(if failed {
                    PodState::Unknown
                } else {
                    PodState::Missing
                });
                t.explorer.set_pod_state(&ctx.conn.id, pod, st);
                t.tabs.set_pod_state(&ctx.conn.id, st);
                let old = t
                    .state
                    .borrow_mut()
                    .conn_states
                    .insert(ctx.conn.id.clone(), st);
                if old.is_some_and(|o| !o.is_up()) && st.is_up() {
                    ctx.toast(format!(
                        "{} is running — the server may need a few seconds to be ready",
                        ctx.conn.name
                    ));
                }
            }
        });
    }
}
