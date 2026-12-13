//! GTK / libadwaita user interface.

pub mod actions;
pub mod conn_dialog;
#[cfg(debug_assertions)]
pub mod debug;
pub mod editor;
pub mod explorer;
pub mod find;
pub mod logs;
pub mod maintenance;
pub mod properties;
pub mod query;
pub mod tabs;
pub mod transfer;
pub mod window;

use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;

use crate::config::{Connection, UiConfig};
use crate::driver::Driver;

/// Opens a new Query tab and runs `(database, text)` in it.
pub type OpenQuery = Rc<dyn Fn(Option<String>, String)>;

/// Everything a page of one connection needs.
pub struct Ctx {
    pub conn: Connection,
    pub driver: Arc<dyn Driver>,
    pub ui: UiConfig,
    pub toasts: adw::ToastOverlay,
}

impl Ctx {
    pub fn toast(&self, msg: impl AsRef<str>) {
        let t = adw::Toast::new(&glib_escape(msg.as_ref()));
        t.set_timeout(4);
        self.toasts.add_toast(t);
    }

    pub fn error(&self, err: &anyhow::Error) {
        let msg = format!("{err:#}");
        eprintln!("dbdeck [{}]: {msg}", self.conn.id);
        let first = msg.lines().next().unwrap_or_default();
        let t = adw::Toast::new(&glib_escape(&format!("{}: {first}", self.conn.name)));
        t.set_timeout(8);
        self.toasts.add_toast(t);
    }

    pub fn window(&self) -> Option<gtk::Window> {
        self.toasts.root().and_downcast::<gtk::Window>()
    }
}

/// Toast titles are Pango markup; escape user/DB text.
pub fn glib_escape(s: &str) -> String {
    gtk::glib::markup_escape_text(s).to_string()
}

/// A dimmed, left-aligned label.
pub fn dim_label(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.add_css_class("dim-label");
    l.set_xalign(0.0);
    l
}

/// Small flat icon button with tooltip.
pub fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(tooltip));
    b.add_css_class("flat");
    b
}

/// Read-only monospace text view inside a scrolled window.
pub fn text_viewer(text: &str) -> (gtk::ScrolledWindow, gtk::TextView) {
    let view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(10)
        .bottom_margin(10)
        .left_margin(12)
        .right_margin(12)
        .build();
    view.buffer().set_text(text);
    let scroll = gtk::ScrolledWindow::builder()
        .child(&view)
        .vexpand(true)
        .hexpand(true)
        .build();
    (scroll, view)
}
