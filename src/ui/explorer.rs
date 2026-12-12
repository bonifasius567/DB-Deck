//! Object Explorer: the sidebar tree of connections and their objects
//! (lazy loading, filter, context menu, refresh), in the style of SSMS / DBeaver.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use super::Ctx;
use super::tabs::{PodAction, Tabs};
use crate::model::{Node, NodeKind, ScriptKind};
use crate::podman::PodState;
use crate::runtime;

/// One row of the tree: a node and the connection it belongs to.
#[derive(Clone)]
pub struct TreeItem {
    pub ctx: Rc<Ctx>,
    pub node: Node,
}

pub struct Explorer {
    pub widget: gtk::Box,
    list: gtk::ListView,
    root: gio::ListStore,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    search: gtk::SearchEntry,
    selection: gtk::SingleSelection,
    tree: gtk::TreeListModel,
    filter: gtk::CustomFilter,
    /// Lowercased filter text.
    query: Rc<RefCell<String>>,
    /// Containers the filter expanded (collapsed again when it is cleared),
    /// and the keys of every row it touched, so each is expanded only once.
    auto_expanded: RefCell<Vec<glib::WeakRef<gtk::TreeListRow>>>,
    auto_seen: RefCell<HashSet<String>>,
    refilter_pending: Cell<bool>,
    tabs: Rc<Tabs>,
    pod_action: PodAction,
    /// Status dot of each visible connection row (rows are recycled, so the
    /// label's widget name says which connection it currently shows).
    dots: RefCell<HashMap<String, glib::WeakRef<gtk::Label>>>,
    pods: RefCell<HashMap<String, PodState>>,
    /// Row the context menu was opened for.
    target: RefCell<Option<gtk::TreeListRow>>,
}

impl Explorer {
    pub fn new(tabs: Rc<Tabs>, pod_action: PodAction) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let search = gtk::SearchEntry::builder()
            .placeholder_text("Filter objects")
            .margin_start(8)
            .margin_end(8)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        widget.append(&search);

        let root = gio::ListStore::new::<glib::BoxedAnyObject>();
        let tree = gtk::TreeListModel::new(root.clone(), false, false, |obj| {
            let item = obj.downcast_ref::<glib::BoxedAnyObject>()?;
            let item = item.borrow::<TreeItem>();
            item.node.expandable.then(|| {
                let store = gio::ListStore::new::<glib::BoxedAnyObject>();
                fill(&store, &item.ctx, &item.node);
                store.upcast::<gio::ListModel>()
            })
        });

        let query: Rc<RefCell<String>> = Rc::default();
        let filter = {
            let query = query.clone();
            gtk::CustomFilter::new(move |obj| {
                let q = query.borrow();
                q.is_empty()
                    || obj
                        .downcast_ref::<gtk::TreeListRow>()
                        .is_some_and(|r| visible(r, &q))
            })
        };
        let filtered = gtk::FilterListModel::new(Some(tree.clone()), Some(filter.clone()));
        let selection = gtk::SingleSelection::builder()
            .model(&filtered)
            .autoselect(false)
            .can_unselect(true)
            .build();

        let list = gtk::ListView::new(Some(selection.clone()), None::<gtk::ListItemFactory>);
        list.add_css_class("navigation-sidebar");
        list.add_css_class("object-tree");
        widget.append(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .vexpand(true)
                .build(),
        );

        let this = Rc::new(Self {
            widget,
            list,
            root,
            search: search.clone(),
            selection,
            tree,
            filter,
            query: query.clone(),
            auto_expanded: RefCell::default(),
            auto_seen: RefCell::default(),
            refilter_pending: Cell::new(false),
            tabs,
            pod_action,
            dots: RefCell::default(),
            pods: RefCell::default(),
            target: RefCell::default(),
        });
        this.list.set_factory(Some(&this.factory()));
        this.install_actions();

        {
            let t = this.clone();
            search.connect_search_changed(move |e| {
                let q = e.text().trim().to_lowercase();
                let was_empty = query.replace(q.clone()).is_empty();
                if q.is_empty() {
                    if !was_empty {
                        t.end_search();
                    }
                    t.filter.changed(gtk::FilterChange::Different);
                } else {
                    t.schedule_refilter();
                }
            });
        }
        {
            // Branches load asynchronously: re-run the search as they arrive.
            let weak = Rc::downgrade(&this);
            this.tree.connect_items_changed(move |_, _, _, _| {
                if let Some(t) = weak.upgrade()
                    && !t.query.borrow().is_empty()
                {
                    t.schedule_refilter();
                }
            });
        }
        {
            let t = this.clone();
            this.list.connect_activate(move |_, pos| {
                if let Some(row) = t.row_at(pos) {
                    t.activate(&row);
                }
            });
        }
        {
            // F5 refreshes, Menu / Shift+F10 opens the context menu.
            let keys = gtk::EventControllerKey::new();
            let t = this.clone();
            keys.connect_key_pressed(move |_, key, _, mods| {
                let menu = key == gdk::Key::Menu
                    || (key == gdk::Key::F10 && mods.contains(gdk::ModifierType::SHIFT_MASK));
                if key != gdk::Key::F5 && !menu {
                    return glib::Propagation::Proceed;
                }
                let Some(row) = t.selected_row() else {
                    return glib::Propagation::Proceed;
                };
                if menu {
                    let anchor = t
                        .list
                        .focus_child()
                        .unwrap_or_else(|| t.list.clone().upcast());
                    t.popup_menu(&row, &anchor, None);
                } else {
                    t.refresh(&row);
                }
                glib::Propagation::Stop
            });
            this.list.add_controller(keys);
        }
        this
    }

    fn factory(self: &Rc<Self>) -> gtk::SignalListItemFactory {
        let factory = gtk::SignalListItemFactory::new();
        let weak = Rc::downgrade(self);
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let icon = gtk::Image::new();
            let label = gtk::Label::new(None);
            label.set_xalign(0.0);
            let detail = super::dim_label("");
            detail.set_hexpand(true);
            detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
            detail.add_css_class("tree-detail");
            let dot = gtk::Label::new(Some("●"));
            dot.add_css_class("status-dot");
            row.append(&icon);
            row.append(&label);
            row.append(&detail);
            row.append(&dot);
            let expander = gtk::TreeExpander::new();
            expander.set_child(Some(&row));
            expander.set_indent_for_icon(true);
            item.set_child(Some(&expander));

            // Right click: select the row and show its menu.
            let click = gtk::GestureClick::builder()
                .button(gdk::BUTTON_SECONDARY)
                .build();
            let (weak, item_ref) = (weak.clone(), item.downgrade());
            click.connect_pressed(move |g, _, x, y| {
                let (Some(t), Some(item)) = (weak.upgrade(), item_ref.upgrade()) else {
                    return;
                };
                let Some(row) = item.item().and_downcast::<gtk::TreeListRow>() else {
                    return;
                };
                t.selection.set_selected(item.position());
                if let Some(w) = g.widget() {
                    t.popup_menu(&row, &w, Some((x, y)));
                }
                g.set_state(gtk::EventSequenceState::Claimed);
            });
            expander.add_controller(click);
        });

        let weak = Rc::downgrade(self);
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
            let Some(row) = item.item().and_downcast::<gtk::TreeListRow>() else {
                return;
            };
            let expander = item
                .child()
                .and_downcast::<gtk::TreeExpander>()
                .expect("expander");
            expander.set_list_row(Some(&row));
            let Some(ti) = tree_item(&row) else { return };
            let content = expander.child().expect("row box");
            let icon = content
                .first_child()
                .and_downcast::<gtk::Image>()
                .expect("icon");
            let label = icon
                .next_sibling()
                .and_downcast::<gtk::Label>()
                .expect("label");
            let detail = label
                .next_sibling()
                .and_downcast::<gtk::Label>()
                .expect("detail");
            let dot = detail
                .next_sibling()
                .and_downcast::<gtk::Label>()
                .expect("dot");

            let node = &ti.node;
            let is_conn = node.kind == NodeKind::Connection;
            icon.set_icon_name(Some(&if is_conn {
                ti.ctx.conn.icon_name()
            } else {
                node.icon().to_string()
            }));
            label.set_text(&node.label);
            detail.set_text(&node.detail);
            set_class(&label, "error-text", node.kind == NodeKind::Error);
            set_class(&label, "conn-label", is_conn);
            set_class(&label, "dim-label", node.kind == NodeKind::Placeholder);
            content.set_tooltip_text((node.kind == NodeKind::Error).then_some(node.label.as_str()));

            // Status dot only on connection rows that have a pod.
            let Some(t) = weak.upgrade() else { return };
            if is_conn && ti.ctx.conn.pod.is_some() {
                dot.set_visible(true);
                dot.set_widget_name(&ti.ctx.conn.id);
                let state = t.pods.borrow().get(&ti.ctx.conn.id).copied();
                paint_dot(&dot, ti.ctx.conn.pod.as_deref().unwrap_or_default(), state);
                t.dots
                    .borrow_mut()
                    .insert(ti.ctx.conn.id.clone(), dot.downgrade());
            } else {
                dot.set_visible(false);
                dot.set_widget_name("");
            }
        });
        factory
    }

    /// Replace the root rows with one row per connection.
    pub fn set_connections(&self, ctxs: &[Rc<Ctx>]) {
        let items: Vec<glib::BoxedAnyObject> = ctxs.iter().map(connection_item).collect();
        // Clear first: the list may bind the new rows (and register their dots) during splice.
        self.dots.borrow_mut().clear();
        self.root.splice(0, self.root.n_items(), &items);
    }

    pub fn set_pod_state(&self, conn_id: &str, pod: &str, state: PodState) {
        self.pods.borrow_mut().insert(conn_id.to_string(), state);
        if let Some(dot) = self.dots.borrow().get(conn_id).and_then(|w| w.upgrade())
            && dot.widget_name() == conn_id
        {
            paint_dot(&dot, pod, Some(state));
        }
    }

    fn row_at(&self, pos: u32) -> Option<gtk::TreeListRow> {
        self.selection.item(pos).and_downcast::<gtk::TreeListRow>()
    }

    pub fn selected_row(&self) -> Option<gtk::TreeListRow> {
        self.selection
            .selected_item()
            .and_downcast::<gtk::TreeListRow>()
    }

    /// Connection and node of the selected row.
    pub fn selected(&self) -> Option<TreeItem> {
        tree_item(&self.selected_row()?)
    }

    /// Select a row by connection id and node path. Expands the deepest loaded
    /// ancestor and returns `false` while the path is not loaded yet.
    pub fn reveal(&self, conn_id: &str, path: &[String]) -> bool {
        let n = self.selection.n_items();
        let mut deepest: Option<(usize, u32, gtk::TreeListRow)> = None;
        for i in 0..n {
            let Some(row) = self.row_at(i) else { continue };
            let Some(ti) = tree_item(&row) else { continue };
            if ti.ctx.conn.id != conn_id
                || matches!(ti.node.kind, NodeKind::Placeholder | NodeKind::Error)
                || !path.starts_with(&ti.node.path)
            {
                continue;
            }
            let depth = ti.node.path.len();
            if deepest.as_ref().is_none_or(|(d, _, _)| depth > *d) {
                deepest = Some((depth, i, row));
            }
        }
        let Some((depth, pos, row)) = deepest else {
            return false;
        };
        if depth == path.len() {
            self.selection.set_selected(pos);
            self.list.scroll_to(pos, gtk::ListScrollFlags::FOCUS, None);
            return true;
        }
        row.set_expanded(true);
        false
    }

    /// Expand newly visible containers and re-evaluate the filter, at most
    /// once per short interval however many branches finish loading.
    fn schedule_refilter(self: &Rc<Self>) {
        if self.refilter_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(120), move || {
            let Some(t) = weak.upgrade() else { return };
            t.refilter_pending.set(false);
            if !t.query.borrow().is_empty() {
                t.expand_for_search();
            }
            t.filter.changed(gtk::FilterChange::Different);
        });
    }

    /// Load every container (connection, database, schema, folder) of the
    /// running connections, so the filter can find objects not opened yet.
    /// Objects themselves (tables, collections, ...) are not expanded.
    fn expand_for_search(&self) {
        let rows: Vec<gtk::TreeListRow> = (0..self.tree.n_items())
            .filter_map(|i| self.tree.item(i).and_downcast::<gtk::TreeListRow>())
            .collect();
        for row in rows {
            if row.is_expanded() || !row.is_expandable() {
                continue;
            }
            let Some(ti) = tree_item(&row) else { continue };
            if !ti.node.kind.is_container() {
                continue;
            }
            let pod = self.pods.borrow().get(&ti.ctx.conn.id).copied();
            if pod.is_some_and(|p| !p.is_up()) {
                continue;
            }
            let key = format!("{}\u{1f}{}", ti.ctx.conn.id, ti.node.path.join("\u{1f}"));
            if !self.auto_seen.borrow_mut().insert(key) {
                continue; // collapsed by the user during this search
            }
            row.set_expanded(true);
            self.auto_expanded.borrow_mut().push(row.downgrade());
        }
    }

    /// Filter cleared: collapse what the search expanded, deepest first.
    fn end_search(&self) {
        for row in self.auto_expanded.take().iter().rev() {
            if let Some(r) = row.upgrade() {
                r.set_expanded(false);
            }
        }
        self.auto_seen.borrow_mut().clear();
    }

    /// Type into the filter box (debug autopilot).
    #[cfg(debug_assertions)]
    pub fn set_filter(&self, text: &str) {
        self.search.set_text(text);
    }

    /// Double click / Enter: open tables, expand containers, open leaves.
    fn activate(&self, row: &gtk::TreeListRow) {
        let Some(ti) = tree_item(row) else { return };
        let node = &ti.node;
        if matches!(node.kind, NodeKind::Placeholder | NodeKind::Error) {
            return;
        }
        let preview = ti.ctx.driver.preview(&node.path);
        if node.kind.is_relation()
            && let Some(p) = preview
        {
            self.tabs
                .open_query(&ti.ctx, p.database, &p.text, true, Some(node.label.clone()));
        } else if row.is_expandable() {
            row.set_expanded(!row.is_expanded());
        } else if let Some(p) = preview {
            self.tabs
                .open_query(&ti.ctx, p.database, &p.text, true, Some(node.label.clone()));
        } else if ti
            .ctx
            .driver
            .scripts(&node.path)
            .contains(&ScriptKind::Create)
        {
            self.script(&ti, ScriptKind::Create);
        }
    }

    /// Reload the children of a row (expanding it if needed).
    fn refresh(&self, row: &gtk::TreeListRow) {
        refresh_row(row);
    }

    /// Drop the server connections and collapse the connection's subtree.
    fn disconnect(&self, ctx: &Rc<Ctx>) {
        for i in 0..self.root.n_items() {
            let Some(obj) = self.root.item(i).and_downcast::<glib::BoxedAnyObject>() else {
                continue;
            };
            if obj.borrow::<TreeItem>().ctx.conn.id == ctx.conn.id {
                // A new item makes the tree drop the cached children.
                self.root.splice(i, 1, &[connection_item(ctx)]);
                break;
            }
        }
        let driver = ctx.driver.clone();
        let ctx = ctx.clone();
        runtime::spawn(async move { driver.disconnect().await }, move |()| {
            ctx.toast(format!("{}: disconnected", ctx.conn.name));
        });
    }

    fn script(&self, ti: &TreeItem, kind: ScriptKind) {
        let driver = ti.ctx.driver.clone();
        let path = ti.node.path.clone();
        let (ctx, tabs) = (ti.ctx.clone(), self.tabs.clone());
        let title = format!("{} · {}", ti.node.label, kind.label());
        runtime::spawn(
            async move { driver.script(&path, kind).await },
            move |res| match res {
                Ok(p) => {
                    tabs.open_query(&ctx, p.database, &p.text, false, Some(title));
                }
                Err(e) => ctx.error(&e),
            },
        );
    }

    fn new_query(&self, ti: &TreeItem) {
        let db = ti.ctx.driver.context_of(&ti.node.path);
        self.tabs.open_query(&ti.ctx, db, "", false, None);
    }

    fn popup_menu(&self, row: &gtk::TreeListRow, anchor: &gtk::Widget, at: Option<(f64, f64)>) {
        let Some(ti) = tree_item(row) else { return };
        if matches!(ti.node.kind, NodeKind::Placeholder | NodeKind::Error) {
            return;
        }
        self.target.replace(Some(row.clone()));
        let popover = gtk::PopoverMenu::from_model(Some(&menu_for(&ti, row)));
        popover.set_parent(anchor);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        if let Some((x, y)) = at {
            popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        }
        popover.connect_closed(|p| {
            // Unparent after the activated action ran.
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        popover.popup();
    }

    fn install_actions(self: &Rc<Self>) {
        let group = gio::SimpleActionGroup::new();
        let add = |name: &str, param: Option<&glib::VariantTy>, f: TreeAction| {
            let a = gio::SimpleAction::new(name, param);
            let weak = Rc::downgrade(self);
            a.connect_activate(move |_, v| {
                let Some(t) = weak.upgrade() else { return };
                let Some(row) = t.target.borrow().clone() else {
                    return;
                };
                let Some(ti) = tree_item(&row) else { return };
                let arg = v
                    .and_then(|v| v.str().map(str::to_owned))
                    .unwrap_or_default();
                f(&t, ti, row, arg);
            });
            group.add_action(&a);
        };
        let s = Some(glib::VariantTy::STRING);
        add("new-query", None, Box::new(|t, ti, _, _| t.new_query(&ti)));
        add(
            "open",
            None,
            Box::new(|t, ti, _, _| {
                if let Some(p) = ti.ctx.driver.preview(&ti.node.path) {
                    t.tabs.open_query(
                        &ti.ctx,
                        p.database,
                        &p.text,
                        true,
                        Some(ti.node.label.clone()),
                    );
                }
            }),
        );
        add(
            "script",
            s,
            Box::new(|t, ti, _, kind| {
                if let Some(k) = ScriptKind::from_id(&kind) {
                    t.script(&ti, k);
                }
            }),
        );
        add(
            "properties",
            None,
            Box::new(|t, ti, _, _| t.tabs.open_properties(&ti.ctx, &ti.node)),
        );
        add(
            "copy-name",
            None,
            Box::new(|t, ti, _, _| {
                t.widget.clipboard().set_text(&qualified_name(&ti.node));
                ti.ctx.toast("Name copied");
            }),
        );
        add("refresh", None, Box::new(|t, _, row, _| t.refresh(&row)));
        add(
            "disconnect",
            None,
            Box::new(|t, ti, _, _| t.disconnect(&ti.ctx)),
        );
        add(
            "pod",
            s,
            Box::new(|t, ti, _, action| {
                let action: &'static str = match action.as_str() {
                    "start" => "start",
                    "stop" => "stop",
                    _ => "restart",
                };
                (t.pod_action)(ti.ctx.clone(), action);
            }),
        );
        add(
            "logs",
            None,
            Box::new(|t, ti, _, _| t.tabs.open_logs(&ti.ctx)),
        );
        add(
            "maintenance",
            None,
            Box::new(|t, ti, _, _| t.tabs.open_maintenance(&ti.ctx)),
        );
        add(
            "export",
            None,
            Box::new(|_, ti, _, _| {
                let db = ti
                    .ctx
                    .driver
                    .context_of(&ti.node.path)
                    .unwrap_or_else(|| ti.node.label.clone());
                super::transfer::present_export(&ti.ctx, &db);
            }),
        );
        add(
            "import",
            None,
            Box::new(|_, ti, row, _| {
                let db = (ti.node.kind == NodeKind::Database).then(|| {
                    ti.ctx
                        .driver
                        .context_of(&ti.node.path)
                        .unwrap_or_else(|| ti.node.label.clone())
                });
                let conn_row = connection_row(&row);
                super::transfer::present_import(
                    &ti.ctx,
                    db.as_deref(),
                    Rc::new(move || refresh_row(&conn_row)),
                );
            }),
        );
        add(
            "edit-config",
            None,
            Box::new(|t, _, _, _| {
                let _ = t.widget.activate_action("win.edit-config", None);
            }),
        );
        add(
            "remove-connection",
            None,
            Box::new(|t, ti, _, _| {
                let id = ti.ctx.conn.id.to_variant();
                let _ = t.widget.activate_action("win.remove-connection", Some(&id));
            }),
        );
        add(
            "edit-connection",
            None,
            Box::new(|t, ti, _, _| {
                let id = ti.ctx.conn.id.to_variant();
                let _ = t.widget.activate_action("win.edit-connection", Some(&id));
            }),
        );
        self.widget.insert_action_group("tree", Some(&group));
    }
}

/// Handler of a `tree.*` action: explorer, target node, target row, string parameter.
type TreeAction = Box<dyn Fn(&Explorer, TreeItem, gtk::TreeListRow, String)>;

fn connection_item(ctx: &Rc<Ctx>) -> glib::BoxedAnyObject {
    let c = &ctx.conn;
    let node = Node {
        path: Vec::new(),
        label: c.name.clone(),
        detail: c.kind.clone(),
        kind: NodeKind::Connection,
        expandable: true,
    };
    glib::BoxedAnyObject::new(TreeItem {
        ctx: ctx.clone(),
        node,
    })
}

fn tree_item(row: &gtk::TreeListRow) -> Option<TreeItem> {
    let obj = row.item().and_downcast::<glib::BoxedAnyObject>()?;
    let ti = obj.borrow::<TreeItem>().clone();
    Some(ti)
}

/// Fill `store` from `Driver::browse` in the background, showing "Loading…" meanwhile.
/// Reload the children of a row (expanding it if needed).
fn refresh_row(row: &gtk::TreeListRow) {
    let Some(ti) = tree_item(row) else { return };
    if !row.is_expandable() {
        return;
    }
    match row.children().and_downcast::<gio::ListStore>() {
        Some(store) if row.is_expanded() => fill(&store, &ti.ctx, &ti.node),
        _ => row.set_expanded(true),
    }
}

/// The connection row a row belongs to.
fn connection_row(row: &gtk::TreeListRow) -> gtk::TreeListRow {
    let mut r = row.clone();
    while let Some(p) = r.parent() {
        r = p;
    }
    r
}

fn fill(store: &gio::ListStore, ctx: &Rc<Ctx>, node: &Node) {
    let item = |n: Node| {
        glib::BoxedAnyObject::new(TreeItem {
            ctx: ctx.clone(),
            node: n,
        })
    };
    store.splice(
        0,
        store.n_items(),
        &[item(placeholder("Loading…", NodeKind::Placeholder))],
    );
    let driver = ctx.driver.clone();
    let path = node.path.clone();
    let is_root = node.kind == NodeKind::Connection;
    let (s, ctx) = (store.clone(), ctx.clone());
    runtime::spawn(async move { driver.browse(&path).await }, move |res| {
        let item = |n: Node| {
            glib::BoxedAnyObject::new(TreeItem {
                ctx: ctx.clone(),
                node: n,
            })
        };
        let items: Vec<glib::BoxedAnyObject> = match res {
            Ok(nodes) if nodes.is_empty() => {
                vec![item(placeholder("(empty)", NodeKind::Placeholder))]
            }
            Ok(nodes) => nodes.into_iter().map(item).collect(),
            Err(e) => {
                if is_root {
                    ctx.error(&e);
                }
                let msg = format!("{e:#}");
                vec![item(placeholder(
                    msg.lines().next().unwrap_or("error"),
                    NodeKind::Error,
                ))]
            }
        };
        s.splice(0, s.n_items(), &items);
    });
}

fn placeholder(label: &str, kind: NodeKind) -> Node {
    Node {
        path: Vec::new(),
        label: label.to_string(),
        detail: String::new(),
        kind,
        expandable: false,
    }
}

/// Filter rule: a row is shown when it or one of its ancestors matches (so a
/// matching table keeps its columns), or when something loaded below it
/// matches (the path down to a match). Branches still loading stay visible.
fn visible(row: &gtk::TreeListRow, query: &str) -> bool {
    let Some(ti) = tree_item(row) else {
        return true;
    };
    if ti.node.kind == NodeKind::Error || is_loading(&ti.node) {
        return true;
    }
    let mut cur = Some(row.clone());
    while let Some(r) = cur {
        if label_matches(&r, query) {
            return true;
        }
        cur = r.parent();
    }
    match_below(row, query)
}

fn is_loading(node: &Node) -> bool {
    node.kind == NodeKind::Placeholder && node.label == "Loading…"
}

fn label_matches(row: &gtk::TreeListRow, query: &str) -> bool {
    tree_item(row).is_some_and(|ti| {
        !matches!(ti.node.kind, NodeKind::Placeholder | NodeKind::Error)
            && ti.node.label.to_lowercase().contains(query)
    })
}

/// A loaded descendant matches, or a container below has not loaded yet.
fn match_below(row: &gtk::TreeListRow, query: &str) -> bool {
    if !row.is_expanded() {
        return row.is_expandable() && tree_item(row).is_some_and(|ti| ti.node.kind.is_container());
    }
    let n = row.children().map_or(0, |m| m.n_items());
    (0..n).filter_map(|i| row.child_row(i)).any(|child| {
        tree_item(&child).is_some_and(|ti| is_loading(&ti.node))
            || label_matches(&child, query)
            || match_below(&child, query)
    })
}

/// Name to copy: `schema.table` for objects inside a schema, else the label.
fn qualified_name(node: &Node) -> String {
    match node.path.as_slice() {
        [_, schema, folder, _] if folder.starts_with('@') && !schema.starts_with('@') => {
            format!("{schema}.{}", node.label)
        }
        _ => node.label.clone(),
    }
}

fn menu_for(ti: &TreeItem, row: &gtk::TreeListRow) -> gio::Menu {
    use NodeKind as K;
    let node = &ti.node;
    let driver = &ti.ctx.driver;
    let menu = gio::Menu::new();

    let main = gio::Menu::new();
    let preview = driver.preview(&node.path).is_some();
    if node.kind.is_relation() && preview {
        main.append(
            Some(&format!("Select Top {}", ti.ctx.ui.row_limit.max(1))),
            Some("tree.open"),
        );
    } else if preview {
        main.append(Some("Open"), Some("tree.open"));
    }
    if matches!(node.kind, K::Connection | K::Database | K::Schema) {
        main.append(Some("New Query"), Some("tree.new-query"));
    }
    menu.append_section(None, &main);

    let scripts = driver.scripts(&node.path);
    if !scripts.is_empty() {
        let sub = gio::Menu::new();
        for k in scripts {
            sub.append(Some(k.label()), Some(&format!("tree.script::{}", k.id())));
        }
        let section = gio::Menu::new();
        section.append_submenu(Some("Script As"), &sub);
        menu.append_section(None, &section);
    }

    let misc = gio::Menu::new();
    if matches!(
        node.kind,
        K::Connection
            | K::Database
            | K::Schema
            | K::Table
            | K::View
            | K::MatView
            | K::Collection
            | K::Key
            | K::Topic
    ) {
        misc.append(Some("Properties"), Some("tree.properties"));
    }
    if node.kind != K::Connection {
        misc.append(Some("Copy Name"), Some("tree.copy-name"));
    }
    if row.is_expandable() {
        misc.append(Some("Refresh"), Some("tree.refresh"));
    }
    menu.append_section(None, &misc);

    if !crate::transfer::Format::for_kind(&ti.ctx.conn.kind).is_empty()
        && matches!(node.kind, K::Connection | K::Database)
    {
        let data = gio::Menu::new();
        if node.kind == K::Database {
            data.append(Some("Export…"), Some("tree.export"));
        }
        data.append(Some("Import…"), Some("tree.import"));
        menu.append_section(None, &data);
    }

    if node.kind == K::Connection {
        let conn = gio::Menu::new();
        conn.append(Some("Disconnect"), Some("tree.disconnect"));
        if ti.ctx.conn.pod.is_some() {
            let pod = gio::Menu::new();
            pod.append(Some("Start"), Some("tree.pod::start"));
            pod.append(Some("Stop"), Some("tree.pod::stop"));
            pod.append(Some("Restart"), Some("tree.pod::restart"));
            conn.append_submenu(Some("Pod"), &pod);
        }
        if ti.ctx.conn.container.is_some() {
            conn.append(Some("Log"), Some("tree.logs"));
        }
        conn.append(Some("Maintenance"), Some("tree.maintenance"));
        conn.append(Some("Edit config.toml"), Some("tree.edit-config"));
        menu.append_section(None, &conn);
        let manage = gio::Menu::new();
        manage.append(Some("Edit Connection…"), Some("tree.edit-connection"));
        manage.append(Some("Remove Connection…"), Some("tree.remove-connection"));
        menu.append_section(None, &manage);
    }
    menu
}

fn set_class(w: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        w.add_css_class(class);
    } else {
        w.remove_css_class(class);
    }
}

fn paint_dot(dot: &gtk::Label, pod: &str, state: Option<PodState>) {
    for c in ["running", "degraded", "stopped", "missing"] {
        dot.remove_css_class(c);
    }
    match state {
        Some(st) => {
            dot.add_css_class(st.css_class());
            dot.set_tooltip_text(Some(&format!("Pod {pod}: {}", st.label())));
        }
        None => dot.set_tooltip_text(Some(&format!("Pod {pod}"))),
    }
}
