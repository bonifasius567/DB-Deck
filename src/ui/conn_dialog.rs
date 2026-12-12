//! "Add Connection" / "Edit Connection" dialog: a form that writes a
//! `[[connection]]` in config.toml.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;

use super::glib_escape;
use crate::config::{self, NewConnection, TlsMode};
use crate::{driver, runtime};

/// (config kind, label shown in the dropdown)
const KINDS: [(&str, &str); 8] = [
    ("postgres", "PostgreSQL"),
    ("sqlserver", "SQL Server"),
    ("mysql", "MySQL / MariaDB"),
    ("sqlite", "SQLite (file)"),
    ("mongodb", "MongoDB"),
    ("redis", "Redis"),
    ("kafka", "Kafka"),
    ("none", "Pod only (no database)"),
];

/// What the dialog does on Save.
pub enum Mode {
    Add,
    /// Edit the connection whose current (raw) fields are given.
    Edit(Box<NewConnection>),
}

struct Form {
    name: adw::EntryRow,
    id: adw::EntryRow,
    kind: adw::ComboRow,
    /// Config kinds in dropdown order (an unknown kind of an edited connection is appended).
    kinds: Vec<String>,
    host: adw::EntryRow,
    port: adw::SpinRow,
    user: adw::EntryRow,
    password: adw::PasswordEntryRow,
    database: adw::EntryRow,
    /// Encryption of the connection, [`TlsMode::ALL`] order.
    tls: adw::ComboRow,
    pod: adw::EntryRow,
    container: adw::EntryRow,
    general: adw::PreferencesGroup,
    test_row: adw::ActionRow,
    save: gtk::Button,
    /// Ids that the new id must not collide with.
    taken: Vec<String>,
    /// Id of the connection being edited.
    editing: Option<String>,
    /// The user typed an id / port themselves: stop filling them in.
    id_touched: Cell<bool>,
    port_touched: Cell<bool>,
    /// Set while the form changes a field itself.
    filling: Cell<bool>,
}

/// Show the dialog. `existing` are the ids of all connections; `on_saved(id)`
/// runs after config.toml was written.
pub fn present(
    parent: &impl IsA<gtk::Widget>,
    mode: Mode,
    existing: Vec<String>,
    on_saved: Rc<dyn Fn(String)>,
) {
    let entry = |title: &str| adw::EntryRow::builder().title(title).build();
    let original = match &mode {
        Mode::Add => None,
        Mode::Edit(c) => Some((**c).clone()),
    };
    let mut kinds: Vec<String> = KINDS.iter().map(|k| k.0.to_string()).collect();
    let mut labels: Vec<String> = KINDS.iter().map(|k| k.1.to_string()).collect();
    let current_kind = original.as_ref().map(|c| canonical_kind(&c.kind));
    if let Some(k) = &current_kind
        && !kinds.contains(k)
    {
        kinds.push(k.clone());
        labels.push(k.clone());
    }
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let editing = original.as_ref().map(|c| c.id.clone());
    let form = Rc::new(Form {
        name: entry("Name"),
        id: entry("ID (unique: letters, digits, - and _)"),
        kind: adw::ComboRow::builder()
            .title("Type")
            .model(&gtk::StringList::new(&label_refs))
            .build(),
        kinds,
        host: adw::EntryRow::builder()
            .title("Host")
            .text("127.0.0.1")
            .build(),
        port: adw::SpinRow::builder()
            .title("Port")
            .adjustment(&gtk::Adjustment::new(5432.0, 1.0, 65535.0, 1.0, 10.0, 0.0))
            .build(),
        user: entry("User"),
        password: adw::PasswordEntryRow::builder().title("Password").build(),
        database: entry("Default database"),
        tls: {
            let labels: Vec<&str> = TlsMode::ALL.iter().map(|m| m.label()).collect();
            adw::ComboRow::builder()
                .title("Encryption (TLS)")
                .model(&gtk::StringList::new(&labels))
                .build()
        },
        pod: entry("Pod"),
        container: entry("Container (for the Log tab)"),
        general: adw::PreferencesGroup::builder().title("Connection").build(),
        test_row: adw::ActionRow::builder()
            .title("Test connection")
            .subtitle("Not tested yet")
            .subtitle_lines(3)
            .build(),
        save: gtk::Button::builder()
            .label("Save")
            .sensitive(false)
            .css_classes(["suggested-action"])
            .build(),
        taken: existing
            .into_iter()
            .filter(|id| Some(id) != editing.as_ref())
            .collect(),
        editing,
        id_touched: Cell::new(original.is_some()),
        port_touched: Cell::new(original.is_some()),
        filling: Cell::new(false),
    });

    form.general.add(&form.name);
    form.general.add(&form.id);
    form.general.add(&form.kind);
    let server = adw::PreferencesGroup::builder()
        .title("Server")
        .description(
            "Settings are stored encrypted in config.toml. Values may also use \
             ${VAR} from env_file (e.g. ${POSTGRES_PASSWORD}).",
        )
        .build();
    for row in [
        form.host.upcast_ref::<gtk::Widget>(),
        form.port.upcast_ref(),
        form.user.upcast_ref(),
        form.password.upcast_ref(),
        form.database.upcast_ref(),
        form.tls.upcast_ref(),
    ] {
        server.add(row);
    }
    let podman = adw::PreferencesGroup::builder()
        .title("Podman (optional)")
        .description("Used for the status dot, pod start/stop, the banner and the Log tab.")
        .build();
    podman.add(&form.pod);
    podman.add(&form.container);
    let check = adw::PreferencesGroup::new();
    let test = gtk::Button::builder()
        .label("Test")
        .valign(gtk::Align::Center)
        .build();
    form.test_row.add_suffix(&test);
    check.add(&form.test_row);
    if original.is_some() {
        check.set_description(Some(
            "Actions, options and comments of this connection are kept. \
             Tabs that are already open keep the old settings until they are reopened.",
        ));
    }

    let page = adw::PreferencesPage::new();
    for g in [&form.general, &server, &podman, &check] {
        page.add(g);
    }
    let cancel = gtk::Button::with_label("Cancel");
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&form.save);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&page));
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&toolbar));
    let dialog = adw::Dialog::builder()
        .title(if original.is_some() {
            "Edit Connection"
        } else {
            "Add Connection"
        })
        .content_width(520)
        .content_height(720)
        .child(&toasts)
        .build();

    if let Some(c) = &original {
        form.fill(|| {
            form.name.set_text(&c.name);
            form.id.set_text(&c.id);
            let k = canonical_kind(&c.kind);
            let idx = form.kinds.iter().position(|x| *x == k).unwrap_or(0);
            form.kind.set_selected(idx as u32);
            form.host.set_text(&c.host);
            let port = if c.port != 0 {
                c.port
            } else {
                config::default_port(&k)
            };
            if port != 0 {
                form.port.set_value(f64::from(port));
            }
            form.user.set_text(&c.user);
            form.password.set_text(&c.password);
            form.database.set_text(&c.database);
            let tls = TlsMode::from_key(&c.tls).unwrap_or_default();
            let idx = TlsMode::ALL.iter().position(|m| *m == tls).unwrap_or(0);
            form.tls.set_selected(idx as u32);
            form.pod.set_text(&c.pod);
            form.container.set_text(&c.container);
        });
    }

    // ── behaviour ──
    {
        let f = form.clone();
        form.name.connect_changed(move |e| {
            if !f.id_touched.get() {
                f.fill(|| f.id.set_text(&super::actions::slug(&e.text())));
            }
            f.validate();
        });
    }
    {
        let f = form.clone();
        form.id.connect_changed(move |_| {
            if !f.filling.get() {
                f.id_touched.set(true);
            }
            f.validate();
        });
    }
    {
        let f = form.clone();
        form.port.connect_value_notify(move |_| {
            if !f.filling.get() {
                f.port_touched.set(true);
            }
        });
    }
    {
        let f = form.clone();
        form.kind.connect_selected_notify(move |_| f.kind_changed());
    }
    {
        let f = form.clone();
        test.connect_clicked(move |b| f.test(b));
    }
    {
        let d = dialog.clone();
        cancel.connect_clicked(move |_| {
            d.close();
        });
    }
    {
        let (f, d, toasts) = (form.clone(), dialog.clone(), toasts.clone());
        form.save.connect_clicked(move |_| {
            let c = f.collect();
            let result = match &f.editing {
                Some(old) => config::update_connection(old, &c),
                None => config::add_connection(&c),
            };
            match result {
                Ok(()) => {
                    d.close();
                    on_saved(c.id);
                }
                Err(e) => {
                    let t = adw::Toast::new(&glib_escape(&format!("Could not save: {e:#}")));
                    t.set_timeout(8);
                    toasts.add_toast(t);
                }
            }
        });
    }
    // Enter in a text field saves, like a normal form.
    for e in [
        &form.name,
        &form.id,
        &form.host,
        &form.user,
        &form.database,
        &form.pod,
        &form.container,
    ] {
        let save = form.save.clone();
        e.connect_entry_activated(move |_| {
            if save.is_sensitive() {
                save.emit_clicked();
            }
        });
    }

    form.kind_changed();
    form.validate();
    dialog.set_focus(Some(&form.name));
    dialog.present(Some(parent));
}

/// Map kind aliases (`postgresql`, `mssql`, ...) to the dropdown's kinds.
fn canonical_kind(kind: &str) -> String {
    match kind {
        "postgresql" => "postgres",
        "mssql" => "sqlserver",
        "mongo" => "mongodb",
        "valkey" => "redis",
        "mariadb" => "mysql",
        "sqlite3" => "sqlite",
        other => other,
    }
    .to_string()
}

impl Form {
    fn kind(&self) -> String {
        self.kinds
            .get(self.kind.selected() as usize)
            .cloned()
            .unwrap_or_else(|| "postgres".into())
    }

    /// Change a field without marking it as edited by the user.
    fn fill(&self, f: impl FnOnce()) {
        self.filling.set(true);
        f();
        self.filling.set(false);
    }

    fn kind_changed(&self) {
        let kind = self.kind();
        let kind = kind.as_str();
        if !self.port_touched.get() && config::default_port(kind) != 0 {
            self.fill(|| self.port.set_value(f64::from(config::default_port(kind))));
        }
        let db = !matches!(kind, "kafka" | "none");
        let server = !matches!(kind, "none" | "sqlite");
        self.host.set_visible(server);
        self.port.set_visible(server);
        self.user.set_visible(db && server && kind != "redis");
        self.password.set_visible(db && server);
        self.tls.set_visible(server);
        self.database.set_visible(db);
        self.database.set_title(match kind {
            "redis" => "Default DB (a number, e.g. 0)",
            "mongodb" => "Default database (e.g. admin)",
            "sqlserver" => "Default database (e.g. master)",
            "mysql" => "Default database (optional)",
            "sqlite" => "Database file (e.g. ~/data/app.db)",
            _ => "Default database (e.g. postgres)",
        });
        self.test_row.set_subtitle("Not tested yet");
    }

    /// Enable Save only for a usable name and a free, valid id.
    fn validate(&self) {
        let id = self.id.text();
        let named = !self.name.text().trim().is_empty();
        let error = if !named {
            Some("Enter a connection name")
        } else if !config::valid_id(&id) {
            Some("The ID may only contain letters, digits, - and _")
        } else if self.taken.iter().any(|e| e.as_str() == id.as_str()) {
            Some("The ID is already used by another connection")
        } else {
            None
        };
        if error.is_some() && named && !id.is_empty() {
            self.id.add_css_class("error");
        } else {
            self.id.remove_css_class("error");
        }
        self.general
            .set_description(error.filter(|_| !self.name.text().is_empty()));
        self.save.set_sensitive(error.is_none());
    }

    fn collect(&self) -> NewConnection {
        let kind = self.kind();
        let visible = |e: &adw::EntryRow| {
            if e.is_visible() {
                e.text().to_string()
            } else {
                String::new()
            }
        };
        NewConnection {
            id: self.id.text().trim().to_string(),
            name: self.name.text().trim().to_string(),
            host: if matches!(kind.as_str(), "none" | "sqlite") {
                "127.0.0.1".into()
            } else {
                self.host.text().trim().to_string()
            },
            port: if matches!(kind.as_str(), "none" | "sqlite") {
                0
            } else {
                self.port.value() as u16
            },
            kind,
            user: visible(&self.user),
            password: if self.password.is_visible() {
                self.password.text().to_string()
            } else {
                String::new()
            },
            database: visible(&self.database),
            pod: self.pod.text().to_string(),
            container: self.container.text().to_string(),
            tls: if self.tls.is_visible() {
                TlsMode::ALL
                    .get(self.tls.selected() as usize)
                    .copied()
                    .unwrap_or_default()
                    .key()
                    .to_string()
            } else {
                String::new()
            },
        }
    }

    /// Connect with the values in the form (variables filled in) and show the server version.
    fn test(&self, button: &gtk::Button) {
        let mut c = self.collect();
        if c.name.is_empty() {
            c.name = "test".into();
        }
        if !config::valid_id(&c.id) || self.taken.contains(&c.id) {
            c.id = "dbdeck-test-connection".into();
        }
        let (conn, ui) = match config::preview_connection(&c, self.editing.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                self.test_row.set_subtitle(&glib_escape(&format!("{e:#}")));
                return;
            }
        };
        let drv = driver::create(&conn, &ui);
        self.test_row.set_subtitle("Connecting…");
        button.set_sensitive(false);
        let (row, button) = (self.test_row.clone(), button.clone());
        runtime::spawn(
            async move {
                let r = drv.ping().await;
                drv.disconnect().await;
                r
            },
            move |res| {
                button.set_sensitive(true);
                let text = match res {
                    Ok(v) => format!("✓ Connected — {}", v.lines().next().unwrap_or_default()),
                    Err(e) => format!("✗ {}", format!("{e:#}").lines().next().unwrap_or_default()),
                };
                row.set_subtitle(&glib_escape(&text));
            },
        );
    }
}
