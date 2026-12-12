//! Main window: connection sidebar + per-connection content pages.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use super::conn_view::ConnView;
use super::{Ctx, glib_escape};
use crate::config::{self, Config};
use crate::podman::{self, PodState};
use crate::{driver, runtime};

pub struct Window {
    pub window: adw::ApplicationWindow,
    split: adw::NavigationSplitView,
    toasts: adw::ToastOverlay,
    list: gtk::ListBox,
    empty_page: adw::NavigationPage,
    state: RefCell<State>,
    css_user: gtk::CssProvider,
}

#[derive(Default)]
struct State {
    cfg: Option<Config>,
    views: HashMap<String, Rc<ConnView>>,
    dots: HashMap<String, gtk::Label>,
    pods: HashMap<String, PodState>,
    poll: Option<glib::SourceId>,
}

impl Window {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let toasts = adw::ToastOverlay::new();

        // ── sidebar ──
        let menu = gio::Menu::new();
        menu.append(Some("Muat ulang konfigurasi"), Some("win.reload"));
        menu.append(Some("Edit config.toml"), Some("win.edit-config"));
        menu.append(Some("Buka folder konfigurasi"), Some("win.open-config-dir"));
        menu.append(Some("Tentang DB Deck"), Some("win.about"));
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .build();
        menu_button.set_tooltip_text(Some("Menu"));
        let side_header = adw::HeaderBar::new();
        side_header.pack_end(&menu_button);
        let refresh = super::icon_button("view-refresh-symbolic", "Cek status pod");
        side_header.pack_start(&refresh);

        let list = gtk::ListBox::new();
        list.add_css_class("navigation-sidebar");
        list.set_selection_mode(gtk::SelectionMode::Single);
        let side_toolbar = adw::ToolbarView::new();
        side_toolbar.add_top_bar(&side_header);
        side_toolbar.set_content(Some(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .vexpand(true)
                .build(),
        ));
        let sidebar = adw::NavigationPage::builder()
            .title("DB Deck")
            .child(&side_toolbar)
            .build();

        // ── empty content ──
        let status = adw::StatusPage::builder()
            .icon_name("drive-harddisk-symbolic")
            .title("Pilih koneksi")
            .description("Koneksi diatur di ~/.config/dbdeck/config.toml")
            .build();
        let empty_toolbar = adw::ToolbarView::new();
        empty_toolbar.add_top_bar(&adw::HeaderBar::new());
        empty_toolbar.set_content(Some(&status));
        let empty_page = adw::NavigationPage::builder()
            .title("DB Deck")
            .child(&empty_toolbar)
            .build();

        let split = adw::NavigationSplitView::builder()
            .sidebar(&sidebar)
            .content(&empty_page)
            .min_sidebar_width(220.0)
            .max_sidebar_width(300.0)
            .build();
        toasts.set_child(Some(&split));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("DB Deck")
            .default_width(1240)
            .default_height(800)
            .width_request(360)
            .height_request(400)
            .content(&toasts)
            .build();
        let bp = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            720.0,
            adw::LengthUnit::Sp,
        ));
        bp.add_setter(&split, "collapsed", Some(&true.to_value()));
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
            list,
            empty_page,
            state: RefCell::new(State::default()),
            css_user,
        });

        this.install_actions();
        let t = this.clone();
        refresh.connect_clicked(move |_| t.poll_pods());
        let t = this.clone();
        this.list.connect_row_selected(move |_, row| {
            if let Some(row) = row {
                t.show_connection(&row.widget_name());
            }
        });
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
        if let Some(app) = self.window.application() {
            app.set_accels_for_action("win.reload", &["<Ctrl>r", "F5"]);
            app.set_accels_for_action("window.close", &["<Ctrl>w"]);
        }
    }

    fn launch(&self, path: std::path::PathBuf, folder: bool) {
        let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&path)));
        let toasts = self.toasts.clone();
        let done = move |r: Result<(), glib::Error>| {
            if let Err(e) = r {
                toasts.add_toast(adw::Toast::new(&glib_escape(&format!(
                    "Gagal membuka: {e}"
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
            .comments("Kelola database lokal di pod Podman: PostgreSQL, SQL Server, MongoDB, Redis, Kafka.")
            .license_type(gtk::License::MitX11)
            .build();
        about.present(Some(&self.window));
    }

    /// (Re)load config.toml and the user stylesheet, rebuilding the sidebar.
    pub fn load_config(self: &Rc<Self>) {
        let css_path = config::user_css_path();
        if css_path.exists() {
            self.css_user.load_from_path(&css_path);
        } else {
            self.css_user.load_from_string("");
        }

        let reloading = self.state.borrow().cfg.is_some();
        let selected = self
            .list
            .selected_row()
            .map(|r| r.widget_name().to_string());
        let (cfg, warnings) = match config::load() {
            Ok(v) => v,
            Err(e) => {
                let msg = format!("Konfigurasi tidak valid: {e:#}");
                eprintln!("dbdeck: {msg}");
                let dialog = adw::AlertDialog::new(Some("Gagal memuat config.toml"), Some(&msg));
                dialog.add_response("ok", "Tutup");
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

        // Rebuild the sidebar.
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        let mut state = self.state.borrow_mut();
        state.views.clear();
        state.dots.clear();
        for c in &cfg.connections {
            let row = adw::ActionRow::builder()
                .title(glib_escape(&c.name))
                .subtitle(glib_escape(&format!("{} · {}", c.kind, c.address())))
                .name(&c.id)
                .build();
            row.add_prefix(&gtk::Image::from_icon_name(&c.icon_name()));
            let dot = gtk::Label::new(Some("●"));
            dot.add_css_class("status-dot");
            dot.set_visible(c.pod.is_some());
            row.add_suffix(&dot);
            self.list.append(&row);
            state.dots.insert(c.id.clone(), dot);
        }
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
        state.pods.clear();
        state.cfg = Some(cfg);
        drop(state);

        self.split.set_content(Some(&self.empty_page));
        if let Some(id) = selected {
            self.select(&id);
        } else if self.split.is_collapsed() {
            self.split.set_show_content(false);
        }
        self.poll_pods();
        if reloading && warnings.is_empty() {
            self.toasts
                .add_toast(adw::Toast::new("Konfigurasi dimuat ulang"));
        }
    }

    /// Select a connection by id (debug autopilot).
    #[cfg(debug_assertions)]
    pub fn open(&self, id: &str) {
        self.select(id);
    }

    /// Run text in the selected connection's Query tab (debug autopilot).
    #[cfg(debug_assertions)]
    pub fn run_query(&self, text: &str) {
        let Some(id) = self
            .list
            .selected_row()
            .map(|r| r.widget_name().to_string())
        else {
            return;
        };
        if let Some(v) = self.state.borrow().views.get(&id) {
            v.run_query(text);
        }
    }

    fn select(&self, id: &str) {
        let mut i = 0;
        while let Some(row) = self.list.row_at_index(i) {
            if row.widget_name() == id {
                self.list.select_row(Some(&row));
                return;
            }
            i += 1;
        }
    }

    fn show_connection(self: &Rc<Self>, id: &str) {
        let view = {
            let mut state = self.state.borrow_mut();
            if let Some(v) = state.views.get(id) {
                v.clone()
            } else {
                let Some(cfg) = &state.cfg else { return };
                let Some(conn) = cfg.connections.iter().find(|c| c.id == id).cloned() else {
                    return;
                };
                let ctx = Rc::new(Ctx {
                    driver: driver::create(&conn, &cfg.ui),
                    conn,
                    ui: cfg.ui.clone(),
                    toasts: self.toasts.clone(),
                });
                let weak = Rc::downgrade(self);
                let view = ConnView::new(
                    ctx,
                    Rc::new(move || {
                        if let Some(t) = weak.upgrade() {
                            t.poll_pods();
                        }
                    }),
                );
                if let Some(s) = state
                    .cfg
                    .as_ref()
                    .and_then(|c| c.connections.iter().find(|c| c.id == id))
                    && let Some(pod) = &s.pod
                    && let Some(st) = state.pods.get(pod)
                {
                    view.set_pod_state(*st);
                }
                state.views.insert(id.to_string(), view.clone());
                view
            }
        };
        self.split.set_content(Some(&view.page));
        self.split.set_show_content(true);
    }

    /// Ask podman for pod states and update dots and pages.
    pub fn poll_pods(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        runtime::spawn(podman::pod_states(), move |res| {
            let Some(t) = weak.upgrade() else { return };
            let mut state = t.state.borrow_mut();
            let pods = match res {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("dbdeck: {e:#}");
                    HashMap::new()
                }
            };
            let failed = pods.is_empty();
            let Some(cfg) = state.cfg.clone() else { return };
            for c in &cfg.connections {
                let Some(pod) = &c.pod else { continue };
                let st = pods.get(pod).copied().unwrap_or(if failed {
                    PodState::Unknown
                } else {
                    PodState::Missing
                });
                if let Some(dot) = state.dots.get(&c.id) {
                    for cls in ["running", "degraded", "stopped", "missing"] {
                        dot.remove_css_class(cls);
                    }
                    dot.add_css_class(st.css_class());
                    dot.set_tooltip_text(Some(&format!("Pod {pod}: {}", st.label())));
                }
                if let Some(v) = state.views.get(&c.id) {
                    v.set_pod_state(st);
                }
            }
            state.pods = pods;
        });
    }
}
