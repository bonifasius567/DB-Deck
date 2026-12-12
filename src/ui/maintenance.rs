//! "Maintenance" tab: server info, pod control, built-in and custom actions.

use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::{Ctx, OpenQuery, glib_escape};
use crate::model::{ActionKind, ActionSpec};
use crate::podman::PodState;
use crate::runtime;

pub struct MaintenancePage {
    pub widget: adw::PreferencesPage,
    ctx: Rc<Ctx>,
    pod_row: adw::ActionRow,
    version_row: adw::ActionRow,
}

/// Database the actions run in (the Maintenance tab's context field).
type DbField = Rc<dyn Fn() -> Option<String>>;

impl MaintenancePage {
    pub fn new(
        ctx: Rc<Ctx>,
        open_query: OpenQuery,
        pod_action: Rc<dyn Fn(&'static str)>,
    ) -> Rc<Self> {
        let widget = adw::PreferencesPage::new();

        // ── server ──
        let server = adw::PreferencesGroup::builder().title("Server").build();
        let addr = adw::ActionRow::builder()
            .title("Address")
            .subtitle(glib_escape(&format!(
                "{} · {}",
                ctx.conn.kind,
                ctx.conn.address()
            )))
            .build();
        addr.add_prefix(&gtk::Image::from_icon_name("network-server-symbolic"));
        server.add(&addr);

        let version_row = adw::ActionRow::builder()
            .title("Version")
            .subtitle("Not checked yet")
            .subtitle_lines(2)
            .build();
        version_row.add_prefix(&gtk::Image::from_icon_name("dialog-information-symbolic"));
        let ping = row_button("Test Connection", false);
        version_row.add_suffix(&ping);
        server.add(&version_row);

        let pod_row = adw::ActionRow::builder().title("Pod").subtitle("…").build();
        pod_row.add_prefix(&gtk::Image::from_icon_name("system-run-symbolic"));
        if let Some(pod) = &ctx.conn.pod {
            pod_row.set_title(&glib_escape(&format!("Pod {pod}")));
            let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            buttons.set_valign(gtk::Align::Center);
            for (label, action) in [("Start", "start"), ("Stop", "stop"), ("Restart", "restart")] {
                let b = gtk::Button::with_label(label);
                let pa = pod_action.clone();
                b.connect_clicked(move |_| pa(action));
                buttons.append(&b);
            }
            pod_row.add_suffix(&buttons);
            server.add(&pod_row);
        }
        // Context for actions that run through the driver.
        let db_field: DbField = match ctx.driver.context_label() {
            Some(label) => {
                let entry = adw::EntryRow::builder()
                    .title(format!("{label} for actions"))
                    .text(ctx.conn.database.clone().unwrap_or_default())
                    .build();
                entry.add_prefix(&gtk::Image::from_icon_name("drive-harddisk-symbolic"));
                server.add(&entry);
                Rc::new(move || {
                    let t = entry.text().trim().to_string();
                    (!t.is_empty()).then_some(t)
                })
            }
            None => Rc::new(|| None),
        };
        widget.add(&server);

        // ── actions ──
        let builtin = if ctx.conn.builtin_actions {
            ctx.driver.builtin_actions()
        } else {
            Vec::new()
        };
        if !builtin.is_empty() {
            let group = adw::PreferencesGroup::builder()
                .title("Built-in Actions")
                .description(
                    "Provided by the driver. Hide them with builtin_actions = false in config.toml.",
                )
                .build();
            for spec in builtin {
                group.add(&action_row(&ctx, spec, &db_field, &open_query));
            }
            widget.add(&group);
        }

        let custom = adw::PreferencesGroup::builder()
            .title("Custom Actions")
            .description("From [[connection.action]] in config.toml")
            .build();
        if ctx.conn.actions.is_empty() {
            let row = adw::ActionRow::builder()
                .title("No custom actions yet")
                .subtitle("Add a [[connection.action]], then reload the configuration (Ctrl+R)")
                .build();
            custom.add(&row);
        }
        for spec in ctx.conn.actions.clone() {
            custom.add(&action_row(&ctx, spec, &db_field, &open_query));
        }
        widget.add(&custom);

        let this = Rc::new(Self {
            widget,
            ctx,
            pod_row,
            version_row,
        });
        let t = this.clone();
        ping.connect_clicked(move |_| t.check_version());
        this
    }

    pub fn set_pod_state(&self, state: PodState) {
        self.pod_row.set_subtitle(state.label());
    }

    pub fn check_version(self: &Rc<Self>) {
        self.version_row.set_subtitle("Connecting…");
        let driver = self.ctx.driver.clone();
        let this = self.clone();
        runtime::spawn(async move { driver.ping().await }, move |res| match res {
            Ok(v) => this.version_row.set_subtitle(&glib_escape(&v)),
            Err(e) => {
                let msg = format!("{e:#}");
                this.version_row
                    .set_subtitle(&glib_escape(msg.lines().next().unwrap_or_default()));
            }
        });
    }
}

fn row_button(label: &str, danger: bool) -> gtk::Button {
    let b = gtk::Button::with_label(label);
    b.set_valign(gtk::Align::Center);
    if danger {
        b.add_css_class("destructive-action");
    }
    b
}

fn action_row(
    ctx: &Rc<Ctx>,
    spec: ActionSpec,
    db_field: &DbField,
    open_query: &OpenQuery,
) -> adw::ActionRow {
    let subtitle = if spec.description.is_empty() {
        spec.command.clone()
    } else {
        spec.description.clone()
    };
    let row = adw::ActionRow::builder()
        .title(glib_escape(&spec.label))
        .subtitle(glib_escape(&subtitle))
        .subtitle_lines(2)
        .build();
    row.set_tooltip_text(Some(&spec.command));
    let icon = match spec.kind {
        ActionKind::Query => "utilities-terminal-symbolic",
        ActionKind::Exec => "system-run-symbolic",
        ActionKind::Host => "computer-symbolic",
    };
    row.add_prefix(&gtk::Image::from_icon_name(if spec.danger {
        "dialog-warning-symbolic"
    } else {
        icon
    }));
    let button = row_button("Run", spec.danger);
    row.add_suffix(&button);
    row.set_activatable_widget(Some(&button));

    let (ctx, db_field, open_query) = (ctx.clone(), db_field.clone(), open_query.clone());
    button.connect_clicked(move |b| {
        b.set_sensitive(false);
        let (ctx, spec, db, open_query, b) = (
            ctx.clone(),
            spec.clone(),
            db_field(),
            open_query.clone(),
            b.clone(),
        );
        glib::spawn_future_local(async move {
            super::actions::run(ctx, spec, db, open_query).await;
            b.set_sensitive(true);
        });
    });
    row
}
