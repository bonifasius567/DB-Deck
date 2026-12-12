//! "Log" tab: `podman logs --tail N <container>`.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::{Ctx, dim_label, icon_button};
use crate::{podman, runtime};

pub struct LogsPage {
    pub widget: gtk::Box,
    ctx: Rc<Ctx>,
    view: gtk::TextView,
    scroll: gtk::ScrolledWindow,
    follow: gtk::ToggleButton,
    lines: gtk::SpinButton,
    loading: Cell<bool>,
}

impl LogsPage {
    pub fn new(ctx: Rc<Ctx>) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.add_css_class("toolbar-row");
        let refresh = icon_button("view-refresh-symbolic", "Muat ulang log");
        let follow = gtk::ToggleButton::builder()
            .icon_name("media-playback-start-symbolic")
            .tooltip_text("Ikuti (refresh tiap 3 detik)")
            .build();
        follow.add_css_class("flat");
        let lines = gtk::SpinButton::with_range(50.0, 10_000.0, 50.0);
        lines.set_value(ctx.ui.log_lines as f64);
        lines.set_tooltip_text(Some("Jumlah baris terakhir"));
        let title = dim_label(&match &ctx.conn.container {
            Some(c) => format!("podman logs {c}"),
            None => "Tidak ada `container` di config.toml untuk koneksi ini".into(),
        });
        title.set_hexpand(true);
        let copy = icon_button("edit-copy-symbolic", "Salin log");
        bar.append(&refresh);
        bar.append(&follow);
        bar.append(&title);
        bar.append(&dim_label("Baris"));
        bar.append(&lines);
        bar.append(&copy);
        widget.append(&bar);
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let (scroll, view) = super::text_viewer("");
        view.set_wrap_mode(gtk::WrapMode::None);
        view.add_css_class("log-view");
        widget.append(&scroll);

        let this = Rc::new(Self {
            widget,
            ctx,
            view,
            scroll,
            follow,
            lines,
            loading: Cell::new(false),
        });

        let t = this.clone();
        refresh.connect_clicked(move |_| t.reload());
        let t = this.clone();
        this.lines.connect_value_changed(move |_| t.reload());
        let t = this.clone();
        copy.connect_clicked(move |b| {
            let buf = t.view.buffer();
            let (s, e) = buf.bounds();
            b.clipboard().set_text(&buf.text(&s, &e, false));
        });
        let t = this.clone();
        this.follow.connect_toggled(move |btn| {
            if !btn.is_active() {
                return;
            }
            t.reload();
            let weak = Rc::downgrade(&t);
            glib::timeout_add_seconds_local(3, move || {
                let Some(t) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if !t.follow.is_active() {
                    return glib::ControlFlow::Break;
                }
                if t.widget.is_mapped() {
                    t.reload();
                }
                glib::ControlFlow::Continue
            });
        });
        this
    }

    pub fn reload(self: &Rc<Self>) {
        let Some(container) = self.ctx.conn.container.clone() else {
            return;
        };
        if self.loading.replace(true) {
            return;
        }
        let lines = self.lines.value() as usize;
        let this = self.clone();
        runtime::spawn(podman::logs(container, lines), move |res| {
            this.loading.set(false);
            let text = match res {
                Ok(t) if t.trim().is_empty() => "(log kosong)".to_string(),
                Ok(t) => t,
                Err(e) => format!("{e:#}"),
            };
            this.view.buffer().set_text(&text);
            // Jump to the newest lines.
            let adj = this.scroll.vadjustment();
            glib::idle_add_local_once(move || adj.set_value(adj.upper()));
        });
    }
}
