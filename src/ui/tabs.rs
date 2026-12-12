//! Document tabs on the right: Query, Properties, Log and Maintenance pages.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk::glib;

use super::logs::LogsPage;
use super::maintenance::MaintenancePage;
use super::properties::PropertiesPage;
use super::query::QueryPage;
use super::{Ctx, OpenQuery, glib_escape};
use crate::model::Node;
use crate::podman::PodState;

/// Starts/stops/restarts the pod of a connection, then refreshes pod states.
pub type PodAction = Rc<dyn Fn(Rc<Ctx>, &'static str)>;

struct DocTab {
    ctx: Rc<Ctx>,
    /// Identifies single-instance tabs ("logs", "maintenance", "props:<path>"); empty for queries.
    key: String,
    page: adw::TabPage,
    banner: adw::Banner,
    maintenance: Option<Rc<MaintenancePage>>,
    /// Keeps the page controller (and its signal closures) alive while the tab is open.
    _keep: Rc<dyn Any>,
}

pub struct Tabs {
    pub view: adw::TabView,
    tabs: RefCell<Vec<DocTab>>,
    pods: RefCell<HashMap<String, PodState>>,
    counter: Cell<u32>,
    pod_action: PodAction,
    weak: RefCell<Weak<Tabs>>,
}

impl Tabs {
    pub fn new(pod_action: PodAction) -> Rc<Self> {
        let view = adw::TabView::new();
        let this = Rc::new(Self {
            view,
            tabs: RefCell::default(),
            pods: RefCell::default(),
            counter: Cell::new(0),
            pod_action,
            weak: RefCell::default(),
        });
        this.weak.replace(Rc::downgrade(&this));
        let weak = Rc::downgrade(&this);
        this.view.connect_close_page(move |_, page| {
            if let Some(t) = weak.upgrade() {
                t.tabs.borrow_mut().retain(|d| &d.page != page);
            }
            glib::Propagation::Proceed
        });
        this
    }

    /// Callback that opens a new Query tab for `ctx` and runs the text.
    pub fn query_opener(&self, ctx: &Rc<Ctx>) -> OpenQuery {
        let weak = self.weak.borrow().clone();
        let ctx = ctx.clone();
        Rc::new(move |db, text| {
            if let Some(t) = weak.upgrade() {
                t.open_query(&ctx, db, &text, true, None);
            }
        })
    }

    /// New Query tab. `run` executes the text right away (Select Top N);
    /// otherwise it is only placed in the editor (scripts, New Query).
    pub fn open_query(
        &self,
        ctx: &Rc<Ctx>,
        db: Option<String>,
        text: &str,
        run: bool,
        title: Option<String>,
    ) -> Rc<QueryPage> {
        let page = QueryPage::new(ctx.clone());
        let title = title.unwrap_or_else(|| {
            let n = self.counter.get() + 1;
            self.counter.set(n);
            format!("Query {n}")
        });
        self.add(
            ctx,
            String::new(),
            &title,
            "utilities-terminal-symbolic",
            page.widget.upcast_ref(),
            None,
            page.clone(),
        );
        if run {
            page.run_text(db, text);
        } else {
            page.set_text(db, text);
        }
        let p = page.clone();
        glib::idle_add_local_once(move || p.focus_editor());
        page
    }

    pub fn open_properties(&self, ctx: &Rc<Ctx>, node: &Node) {
        let key = format!("props:{}", node.path.join("/"));
        if self.focus(ctx, &key) {
            return;
        }
        let page = PropertiesPage::new(ctx.clone(), node.clone());
        let title = if node.path.is_empty() {
            format!("Properties · {}", ctx.conn.name)
        } else {
            format!("Properties · {}", node.label)
        };
        self.add(
            ctx,
            key,
            &title,
            "document-properties-symbolic",
            page.widget.upcast_ref(),
            None,
            page.clone(),
        );
        page.load();
    }

    pub fn open_logs(&self, ctx: &Rc<Ctx>) {
        if ctx.conn.container.is_none() {
            ctx.toast("This connection has no `container` in config.toml");
            return;
        }
        if self.focus(ctx, "logs") {
            return;
        }
        let page = LogsPage::new(ctx.clone());
        self.add(
            ctx,
            "logs".into(),
            &format!("Log · {}", ctx.conn.name),
            "text-x-generic-symbolic",
            page.widget.upcast_ref(),
            None,
            page.clone(),
        );
        page.reload();
    }

    pub fn open_maintenance(&self, ctx: &Rc<Ctx>) {
        if self.focus(ctx, "maintenance") {
            return;
        }
        let pod_action = {
            let (ctx, action) = (ctx.clone(), self.pod_action.clone());
            Rc::new(move |a: &'static str| action(ctx.clone(), a))
        };
        let page = MaintenancePage::new(ctx.clone(), self.query_opener(ctx), pod_action);
        if let Some(st) = self.pods.borrow().get(&ctx.conn.id) {
            page.set_pod_state(*st);
        }
        self.add(
            ctx,
            "maintenance".into(),
            &format!("Maintenance · {}", ctx.conn.name),
            "emblem-system-symbolic",
            page.widget.upcast_ref(),
            Some(page.clone()),
            page.clone(),
        );
        page.check_version();
    }

    /// Select an open single-instance tab of this connection.
    fn focus(&self, ctx: &Ctx, key: &str) -> bool {
        let tabs = self.tabs.borrow();
        let Some(t) = tabs
            .iter()
            .find(|t| t.key == key && t.ctx.conn.id == ctx.conn.id)
        else {
            return false;
        };
        self.view.set_selected_page(&t.page);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn add(
        &self,
        ctx: &Rc<Ctx>,
        key: String,
        title: &str,
        icon: &str,
        content: &gtk::Widget,
        maintenance: Option<Rc<MaintenancePage>>,
        keep: Rc<dyn Any>,
    ) {
        let banner = adw::Banner::new("");
        {
            let (ctx, action) = (ctx.clone(), self.pod_action.clone());
            banner.connect_button_clicked(move |_| action(ctx.clone(), "start"));
        }
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&banner);
        toolbar.set_content(Some(content));

        let page = self.view.append(&toolbar);
        page.set_title(&glib_escape(title));
        page.set_tooltip(&glib_escape(&format!("{title} — {}", ctx.conn.name)));
        page.set_icon(Some(&gtk::gio::ThemedIcon::new(icon)));
        if let Some(st) = self.pods.borrow().get(&ctx.conn.id) {
            update_banner(&banner, ctx, *st);
        }
        self.view.set_selected_page(&page);
        self.tabs.borrow_mut().push(DocTab {
            ctx: ctx.clone(),
            key,
            page,
            banner,
            maintenance,
            _keep: keep,
        });
    }

    /// Connection of the selected tab.
    pub fn current_ctx(&self) -> Option<Rc<Ctx>> {
        let page = self.view.selected_page()?;
        self.tabs
            .borrow()
            .iter()
            .find(|t| t.page == page)
            .map(|t| t.ctx.clone())
    }

    pub fn close_current(&self) {
        if let Some(page) = self.view.selected_page() {
            self.view.close_page(&page);
        }
    }

    /// Close every tab of a connection (it was removed from config.toml).
    pub fn close_connection(&self, conn_id: &str) {
        let pages: Vec<adw::TabPage> = self
            .tabs
            .borrow()
            .iter()
            .filter(|t| t.ctx.conn.id == conn_id)
            .map(|t| t.page.clone())
            .collect();
        for p in pages {
            self.view.close_page(&p);
        }
    }

    pub fn set_pod_state(&self, conn_id: &str, state: PodState) {
        let old = self.pods.borrow_mut().insert(conn_id.to_string(), state);
        if old == Some(state) {
            return;
        }
        for t in self
            .tabs
            .borrow()
            .iter()
            .filter(|t| t.ctx.conn.id == conn_id)
        {
            update_banner(&t.banner, &t.ctx, state);
            if let Some(m) = &t.maintenance {
                m.set_pod_state(state);
            }
        }
    }
}

fn update_banner(banner: &adw::Banner, ctx: &Ctx, state: PodState) {
    let Some(pod) = ctx.conn.pod.as_deref() else {
        return;
    };
    match state {
        PodState::Stopped => {
            banner.set_title(&glib_escape(&format!(
                "Pod '{pod}' is stopped — the database is not reachable"
            )));
            banner.set_button_label(Some("Start Pod"));
            banner.set_revealed(true);
        }
        PodState::Missing => {
            banner.set_title(&glib_escape(&format!(
                "Pod '{pod}' does not exist yet — run setup.sh first"
            )));
            banner.set_button_label(None);
            banner.set_revealed(true);
        }
        _ => banner.set_revealed(false),
    }
}
