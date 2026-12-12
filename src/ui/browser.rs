//! "Jelajah" tab: lazily loaded object tree.

use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use super::{Ctx, dim_label, icon_button};
use crate::model::{Node, Preview};
use crate::runtime;

pub struct Browser {
    pub widget: gtk::Box,
    ctx: Rc<Ctx>,
    list: gtk::ListView,
    loaded: std::cell::Cell<bool>,
}

impl Browser {
    pub fn new(ctx: Rc<Ctx>, on_preview: Rc<dyn Fn(Preview)>) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);

        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.add_css_class("toolbar-row");
        let refresh = icon_button("view-refresh-symbolic", "Muat ulang pohon");
        let hint = dim_label("Klik dua kali / Enter pada objek untuk membukanya di tab Query");
        hint.set_hexpand(true);
        hint.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let collapse = icon_button("view-restore-symbolic", "Tutup semua cabang");
        bar.append(&refresh);
        bar.append(&hint);
        bar.append(&collapse);
        widget.append(&bar);
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.set_margin_top(3);
            row.set_margin_bottom(3);
            let icon = gtk::Image::new();
            let label = gtk::Label::new(None);
            label.set_xalign(0.0);
            let detail = dim_label("");
            detail.set_hexpand(true);
            detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
            row.append(&icon);
            row.append(&label);
            row.append(&detail);
            let expander = gtk::TreeExpander::new();
            expander.set_child(Some(&row));
            item.set_child(Some(&expander));
        });
        factory.connect_bind(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
            let Some(row) = item.item().and_downcast::<gtk::TreeListRow>() else {
                return;
            };
            let expander = item
                .child()
                .and_downcast::<gtk::TreeExpander>()
                .expect("expander");
            expander.set_list_row(Some(&row));
            let Some(node) = row.item().and_downcast::<glib::BoxedAnyObject>() else {
                return;
            };
            let node = node.borrow::<Node>();
            let content = expander.child().and_downcast::<gtk::Box>().expect("box");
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
            icon.set_icon_name(Some(node.icon));
            label.set_text(&node.label);
            detail.set_text(&node.detail);
            label.remove_css_class("error-text");
            if node.icon == "dialog-error-symbolic" {
                label.add_css_class("error-text");
            }
        });

        let list = gtk::ListView::new(None::<gtk::SingleSelection>, Some(factory));
        list.add_css_class("navigation-sidebar");
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .build();
        widget.append(&scroll);

        let this = Rc::new(Self {
            widget,
            ctx,
            list,
            loaded: std::cell::Cell::new(false),
        });

        let t = this.clone();
        refresh.connect_clicked(move |_| t.reload());
        let t = this.clone();
        collapse.connect_clicked(move |_| t.reload());

        let ctx = this.ctx.clone();
        this.list.connect_activate(move |list, pos| {
            let Some(model) = list.model() else { return };
            let Some(row) = model.item(pos).and_downcast::<gtk::TreeListRow>() else {
                return;
            };
            let Some(obj) = row.item().and_downcast::<glib::BoxedAnyObject>() else {
                return;
            };
            let path = obj.borrow::<Node>().path.clone();
            if path.is_empty() {
                return; // placeholder row
            }
            match ctx.driver.preview(&path) {
                Some(p) => on_preview(p),
                None if row.is_expandable() => row.set_expanded(!row.is_expanded()),
                None => {}
            }
        });
        this
    }

    /// Load the root the first time the tab is shown.
    pub fn ensure_loaded(&self) {
        if !self.loaded.get() {
            self.reload();
        }
    }

    pub fn reload(&self) {
        self.loaded.set(true);
        let root = children(self.ctx.clone(), Vec::new());
        let ctx = self.ctx.clone();
        let tree = gtk::TreeListModel::new(root, false, false, move |obj| {
            let node = obj.downcast_ref::<glib::BoxedAnyObject>()?;
            let node = node.borrow::<Node>();
            node.expandable
                .then(|| children(ctx.clone(), node.path.clone()).upcast::<gio::ListModel>())
        });
        self.list
            .set_model(Some(&gtk::SingleSelection::new(Some(tree))));
    }
}

/// A list store that fills itself from `Driver::browse(path)` in the background.
fn children(ctx: Rc<Ctx>, path: Vec<String>) -> gio::ListStore {
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    store.append(&glib::BoxedAnyObject::new(placeholder(
        "Memuat…",
        "content-loading-symbolic",
    )));
    let driver = ctx.driver.clone();
    let s = store.clone();
    let p = path.clone();
    runtime::spawn(async move { driver.browse(&p).await }, move |res| {
        let items: Vec<glib::BoxedAnyObject> = match res {
            Ok(nodes) if nodes.is_empty() => {
                vec![glib::BoxedAnyObject::new(placeholder(
                    "(kosong)",
                    "action-unavailable-symbolic",
                ))]
            }
            Ok(nodes) => nodes.into_iter().map(glib::BoxedAnyObject::new).collect(),
            Err(e) => {
                if path.is_empty() {
                    ctx.error(&e);
                }
                let msg = format!("{e:#}");
                vec![glib::BoxedAnyObject::new(placeholder(
                    msg.lines().next().unwrap_or("error"),
                    "dialog-error-symbolic",
                ))]
            }
        };
        s.splice(0, s.n_items(), &items);
    });
    store
}

fn placeholder(label: &str, icon: &'static str) -> Node {
    Node {
        path: Vec::new(),
        label: label.to_string(),
        detail: String::new(),
        icon,
        expandable: false,
    }
}
