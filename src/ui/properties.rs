//! "Properties" tab: sections from `Driver::properties` for one browser node.

use std::rc::Rc;

use adw::prelude::*;

use super::query::result_grid;
use super::{Ctx, dim_label, glib_escape, icon_button};
use crate::model::{Node, NodeKind, PropSection};
use crate::runtime;

pub struct PropertiesPage {
    pub widget: gtk::Box,
    ctx: Rc<Ctx>,
    node: Node,
    spinner: gtk::Spinner,
    /// Holds the PreferencesPage (which scrolls by itself).
    content: adw::Bin,
}

impl PropertiesPage {
    pub fn new(ctx: Rc<Ctx>, node: Node) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.add_css_class("toolbar-row");
        let refresh = icon_button("view-refresh-symbolic", "Reload properties");
        let what = if node.path.is_empty() {
            format!("{} · {}", ctx.conn.name, ctx.conn.address())
        } else {
            format!("{} · {}", ctx.conn.name, node.label)
        };
        let status = dim_label(&what);
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let spinner = gtk::Spinner::new();
        bar.append(&refresh);
        bar.append(&status);
        bar.append(&spinner);
        widget.append(&bar);
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let content = adw::Bin::builder().vexpand(true).build();
        widget.append(&content);

        let this = Rc::new(Self {
            widget,
            ctx,
            node,
            spinner,
            content,
        });
        let t = this.clone();
        refresh.connect_clicked(move |_| t.load());
        this
    }

    pub fn load(self: &Rc<Self>) {
        self.spinner.start();
        let driver = self.ctx.driver.clone();
        let path = self.node.path.clone();
        let this = self.clone();
        runtime::spawn(async move { driver.properties(&path).await }, move |res| {
            this.spinner.stop();
            let mut sections = Vec::new();
            if this.node.kind == NodeKind::Connection {
                sections.push(this.connection_section());
            }
            match res {
                Ok(s) => sections.extend(s),
                Err(e) => {
                    let msg = format!("{e:#}");
                    sections.push(PropSection::rows(
                        "Could not load",
                        vec![("Error".into(), msg)],
                    ));
                }
            }
            this.content.set_child(Some(&build(&sections)));
        });
    }

    /// What config.toml says about the connection (shown even when the server is down).
    fn connection_section(&self) -> PropSection {
        let c = &self.ctx.conn;
        let mut rows = vec![
            ("Name".to_string(), c.name.clone()),
            ("Type".into(), c.kind.clone()),
            ("Address".into(), c.address()),
        ];
        let opt =
            |label: &str, v: &Option<String>| v.as_ref().map(|v| (label.to_string(), v.clone()));
        rows.extend(opt("User", &c.user));
        rows.extend(opt("Default database", &c.database));
        rows.extend(opt("Pod", &c.pod));
        rows.extend(opt("Container", &c.container));
        PropSection::rows("Connection (config.toml)", rows)
    }
}

fn build(sections: &[PropSection]) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::new();
    for s in sections {
        let group = adw::PreferencesGroup::builder()
            .title(glib_escape(&s.title))
            .build();
        for (k, v) in &s.rows {
            if v.contains('\n') || v.chars().count() > 160 {
                // Long values (SQL definitions, ...) as selectable monospace text.
                let label = gtk::Label::builder()
                    .label(v)
                    .selectable(true)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .xalign(0.0)
                    .css_classes(["monospace", "card", "prop-text"])
                    .build();
                let expander = adw::ExpanderRow::builder()
                    .title(glib_escape(k))
                    .subtitle(glib_escape(
                        &v.lines()
                            .next()
                            .unwrap_or_default()
                            .chars()
                            .take(80)
                            .collect::<String>(),
                    ))
                    .expanded(true)
                    .build();
                let row = gtk::ListBoxRow::builder()
                    .child(&label)
                    .activatable(false)
                    .build();
                expander.add_row(&row);
                group.add(&expander);
                continue;
            }
            let row = adw::ActionRow::builder()
                .title(glib_escape(k))
                .subtitle(glib_escape(if v.is_empty() { "—" } else { v }))
                .subtitle_selectable(true)
                .build();
            row.add_css_class("property");
            group.add(&row);
        }
        if let Some(t) = &s.table {
            if t.rows.is_empty() {
                group.set_description(Some("(empty)"));
            } else {
                let grid = result_grid(t);
                let scroll = gtk::ScrolledWindow::builder()
                    .child(&grid)
                    .propagate_natural_height(true)
                    .max_content_height(420)
                    .vscrollbar_policy(gtk::PolicyType::Automatic)
                    .build();
                let frame = gtk::Frame::builder().child(&scroll).build();
                group.add(&frame);
                if t.truncated {
                    group.set_description(Some(&glib_escape(&t.message)));
                }
            }
        }
        page.add(&group);
    }
    page
}
