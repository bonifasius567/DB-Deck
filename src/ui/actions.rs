//! Running maintenance actions: parameter prompt, confirmation, output handling.

use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::{Ctx, OpenQuery, text_viewer};
use crate::model::{ActionKind, ActionSpec, OutputMode};
use crate::{podman, runtime};

/// Run an action end to end. `database` is the context chosen on the Maintenance tab;
/// `open_query` shows "show" query results in a new Query tab.
pub async fn run(ctx: Rc<Ctx>, spec: ActionSpec, database: Option<String>, open_query: OpenQuery) {
    let Some(command) = prompt(&ctx, &spec).await else {
        return;
    };

    // Ask for the destination first so a cancelled dialog runs nothing.
    let save_path = if spec.output == OutputMode::Save {
        let ext = spec.extension.clone().unwrap_or_else(|| {
            if spec.kind == ActionKind::Query {
                "tsv".into()
            } else {
                "txt".into()
            }
        });
        let name = format!(
            "{}-{}-{}.{ext}",
            ctx.conn.id,
            slug(&spec.label),
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        );
        match ask_save_path(&ctx, &name).await {
            Some(p) => Some(p),
            None => return,
        }
    } else {
        None
    };

    match spec.kind {
        ActionKind::Query => {
            let db = spec.database.clone().or(database);
            if spec.output == OutputMode::Show {
                open_query(db, command);
                return;
            }
            let driver = ctx.driver.clone();
            let result =
                runtime::run(async move { driver.execute(db.as_deref(), &command).await }).await;
            match result.and_then(|r| r) {
                Ok(r) => match save_path {
                    Some(path) => write_file(&ctx, &path, r.to_tsv().as_bytes()),
                    None => ctx.toast(format!("{}: {}", spec.label, r.message)),
                },
                Err(e) => ctx.error(&e),
            }
        }
        ActionKind::Exec | ActionKind::Host => {
            // Exec runs inside the container, Host on this machine.
            let container = if spec.kind == ActionKind::Exec {
                ctx.conn.container.clone()
            } else {
                None
            };
            if spec.kind == ActionKind::Exec && container.is_none() {
                ctx.toast("Exec actions need a `container` in config.toml");
                return;
            }
            ctx.toast(format!("Running: {}…", spec.label));
            let env = credentials_env(&ctx.conn);
            let result = runtime::run(async move {
                match container {
                    Some(c) => podman::exec(c, command, env).await,
                    None => podman::host(command, env).await,
                }
            })
            .await;
            let out = match result.and_then(|r| r) {
                Ok(out) => out,
                Err(e) => return ctx.error(&e),
            };
            if !out.success {
                show_output(&ctx, &format!("{} (failed)", spec.label), &out.combined());
                return;
            }
            match (spec.output, save_path) {
                // stderr of a successful run is progress chatter (and is not
                // sent to the journal, where anyone with log access reads it).
                (OutputMode::Save, Some(path)) => write_file(&ctx, &path, &out.stdout),
                (OutputMode::Toast, _) => {
                    let text = out.combined();
                    let line = text
                        .lines()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("selesai");
                    ctx.toast(format!("{}: {line}", spec.label));
                }
                _ => show_output(&ctx, &spec.label, &out.combined()),
            }
        }
    }
}

/// Ask for `{{params}}` and confirm dangerous actions. Returns the final command.
async fn prompt(ctx: &Ctx, spec: &ActionSpec) -> Option<String> {
    let params = spec.params();
    if params.is_empty() && !spec.danger {
        return Some(spec.command.clone());
    }
    let body = if spec.danger {
        format!(
            "{}\n\nThis can delete data and cannot be undone.",
            if !spec.description.is_empty() {
                &spec.description
            } else if !spec.written_command.is_empty() {
                // As written, so `${VAR}` values are not shown.
                &spec.written_command
            } else {
                &spec.command
            }
        )
    } else {
        spec.description.clone()
    };
    let dialog = adw::AlertDialog::new(Some(&spec.label), Some(&body));
    dialog.add_responses(&[("cancel", "Cancel"), ("run", "Run")]);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("run"));
    dialog.set_response_appearance(
        "run",
        if spec.danger {
            adw::ResponseAppearance::Destructive
        } else {
            adw::ResponseAppearance::Suggested
        },
    );

    let mut entries = Vec::new();
    if !params.is_empty() {
        let group = gtk::ListBox::new();
        group.add_css_class("boxed-list");
        group.set_selection_mode(gtk::SelectionMode::None);
        for p in &params {
            let row = adw::EntryRow::builder()
                .title(p)
                .activates_default(true)
                .build();
            // Pre-fill obvious values.
            if p == "database"
                && let Some(db) = &ctx.conn.database
            {
                row.set_text(db);
            }
            group.append(&row);
            entries.push((p.clone(), row));
        }
        dialog.set_extra_child(Some(&group));
        if let Some((_, first)) = entries.first() {
            first.grab_focus();
        }
    }

    let response = dialog.choose_future(Some(&ctx.toasts)).await;
    if response != "run" {
        return None;
    }
    let values: Vec<(String, String)> = entries
        .iter()
        .map(|(n, e)| (n.clone(), e.text().to_string()))
        .collect();
    if let Some((name, _)) = values.iter().find(|(_, v)| v.trim().is_empty()) {
        ctx.toast(format!("'{name}' is empty"));
        return None;
    }
    Some(spec.fill(&values))
}

pub async fn ask_save_path(ctx: &Ctx, initial_name: &str) -> Option<PathBuf> {
    let dialog = gtk::FileDialog::builder()
        .title("Save To")
        .initial_name(initial_name)
        .modal(true)
        .build();
    if let Some(dir) = dirs::download_dir().or_else(dirs::home_dir) {
        dialog.set_initial_folder(Some(&gtk::gio::File::for_path(dir)));
    }
    let window = ctx.window();
    dialog
        .save_future(window.as_ref())
        .await
        .ok()
        .and_then(|f| f.path())
}

/// The connection's credentials for `exec` and `host` actions, passed in the
/// environment so commands can use them without putting them on a command line:
/// `$DBDECK_HOST`, `$DBDECK_PORT`, `$DBDECK_USER`, `$DBDECK_PASSWORD`,
/// `$DBDECK_DATABASE`, plus the variable the kind's own tools read.
fn credentials_env(conn: &crate::config::Connection) -> Vec<(&'static str, String)> {
    let user = conn.user.clone().unwrap_or_default();
    let password = conn.password.clone().unwrap_or_default();
    let mut env = vec![
        ("DBDECK_HOST", conn.host.clone()),
        ("DBDECK_PORT", conn.port.to_string()),
        ("DBDECK_USER", user),
        ("DBDECK_DATABASE", conn.database.clone().unwrap_or_default()),
    ];
    if !password.is_empty() {
        let tool_var = match conn.kind.as_str() {
            "postgres" | "postgresql" => Some("PGPASSWORD"),
            "mysql" | "mariadb" => Some("MYSQL_PWD"),
            "sqlserver" | "mssql" => Some("SQLCMDPASSWORD"),
            "redis" | "valkey" => Some("REDISCLI_AUTH"),
            _ => None,
        };
        if let Some(var) = tool_var {
            env.push((var, password.clone()));
        }
        env.push(("DBDECK_PASSWORD", password));
    }
    env
}

/// Saved output can hold database contents: owner-only.
fn write_file(ctx: &Ctx, path: &PathBuf, bytes: &[u8]) {
    match crate::fsutil::write_private(path, bytes) {
        Ok(()) => ctx.toast(format!(
            "Saved: {} ({})",
            path.display(),
            glib::format_size(bytes.len() as u64)
        )),
        Err(e) => ctx.error(&anyhow::anyhow!("writing {}: {e}", path.display())),
    }
}

/// Dialog with scrollable monospace output and a copy button.
pub fn show_output(ctx: &Ctx, title: &str, text: &str) {
    let text = if text.trim().is_empty() {
        "(no output)"
    } else {
        text
    };
    let (scroll, _) = text_viewer(text);
    let header = adw::HeaderBar::new();
    let copy = super::icon_button("edit-copy-symbolic", "Copy");
    let owned = text.to_string();
    copy.connect_clicked(move |b| b.clipboard().set_text(&owned));
    header.pack_start(&copy);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&scroll));
    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(760)
        .content_height(520)
        .child(&view)
        .build();
    dialog.present(Some(&ctx.toasts));
}

/// Lowercase ASCII slug: `"Backup App!"` → `"backup-app"`.
pub(super) fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}
