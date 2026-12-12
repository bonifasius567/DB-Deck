//! "Export Database" and "Import Database" dialogs.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use super::{Ctx, glib_escape};
use crate::runtime;
use crate::transfer::{self, Format};

/// Shared pieces of both dialogs.
struct Shell {
    dialog: adw::Dialog,
    page: adw::PreferencesPage,
    action: gtk::Button,
    cancel: gtk::Button,
    spinner: gtk::Spinner,
    status: gtk::Label,
}

fn shell(title: &str, action_label: &str, destructive: bool) -> Shell {
    let action = gtk::Button::with_label(action_label);
    action.add_css_class(if destructive {
        "destructive-action"
    } else {
        "suggested-action"
    });
    action.set_sensitive(false);
    let cancel = gtk::Button::with_label("Cancel");
    let spinner = gtk::Spinner::new();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&action);
    header.pack_end(&spinner);
    let page = adw::PreferencesPage::new();
    let status = gtk::Label::builder()
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.0)
        .margin_start(12)
        .margin_end(12)
        .visible(false)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(560)
        .child(&toolbar)
        .build();
    let d = dialog.clone();
    cancel.connect_clicked(move |_| {
        d.close();
    });
    Shell {
        dialog,
        page,
        action,
        cancel,
        spinner,
        status,
    }
}

impl Shell {
    /// Add the form group, then the status line under it.
    fn set_form(&self, group: &adw::PreferencesGroup) {
        self.page.add(group);
        let status_group = adw::PreferencesGroup::new();
        status_group.add(&self.status);
        self.page.add(&status_group);
    }

    fn busy(&self, on: bool, message: &str) {
        self.action.set_sensitive(!on);
        self.cancel.set_sensitive(!on);
        self.dialog.set_can_close(!on);
        if on {
            self.spinner.start();
        } else {
            self.spinner.stop();
        }
        self.status.remove_css_class("error");
        self.status.set_text(message);
        self.status.set_visible(!message.is_empty());
    }

    fn failed(&self, err: &anyhow::Error) {
        self.busy(false, &format!("{err:#}"));
        self.status.add_css_class("error");
    }
}

fn format_row(formats: &[Format]) -> adw::ComboRow {
    let labels: Vec<&str> = formats.iter().map(|f| f.label()).collect();
    adw::ComboRow::builder()
        .title("Format")
        .model(&gtk::StringList::new(&labels))
        .build()
}

/// A row showing a chosen file, with a "Choose…" button.
fn file_row(title: &str) -> (adw::ActionRow, gtk::Button) {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle("No file chosen")
        .subtitle_selectable(true)
        .build();
    let button = gtk::Button::with_label("Choose…");
    button.set_valign(gtk::Align::Center);
    row.add_suffix(&button);
    row.set_activatable_widget(Some(&button));
    (row, button)
}

fn start_folder() -> Option<gio::File> {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .map(gio::File::for_path)
}

/// `name.old-ext` → `name.new-ext` (handles the two-part `.archive.gz`).
fn with_extension(path: &std::path::Path, format: Format) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let stem = Format::for_kind("postgres")
        .iter()
        .chain(Format::for_kind("sqlserver"))
        .chain(Format::for_kind("mongodb"))
        .chain(Format::for_kind("mysql"))
        .chain(Format::for_kind("sqlite"))
        .map(|f| format!(".{}", f.extension()))
        .find_map(|ext| name.strip_suffix(ext.as_str()).map(str::to_owned))
        .unwrap_or_else(|| name.to_string());
    path.with_file_name(format!("{stem}.{}", format.extension()))
}

pub fn present_export(ctx: &Rc<Ctx>, db: &str) {
    if let Some(why) = transfer::unavailable(&ctx.conn) {
        ctx.toast(why);
        return;
    }
    let formats = Format::for_kind(&ctx.conn.kind);
    let s = Rc::new(shell("Export Database", "Export", false));
    let group = adw::PreferencesGroup::builder()
        .title(glib_escape(&format!("{} · {db}", ctx.conn.name)))
        .description(transfer::note(&ctx.conn.kind, true))
        .build();
    let format = format_row(formats);
    let (file, choose) = file_row("Save to");
    group.add(&format);
    group.add(&file);
    s.set_form(&group);

    let dest: Rc<RefCell<Option<PathBuf>>> = Rc::default();
    let selected = move |row: &adw::ComboRow| formats[row.selected() as usize % formats.len()];
    {
        let (dest, file, s) = (dest.clone(), file.clone(), s.clone());
        format.connect_selected_notify(move |row| {
            let mut d = dest.borrow_mut();
            if let Some(p) = d.as_mut() {
                *p = with_extension(p, selected(row));
                file.set_subtitle(&glib_escape(&p.display().to_string()));
            }
            s.action.set_sensitive(d.is_some());
        });
    }
    {
        let (dest, file, s, format, ctx) = (
            dest.clone(),
            file.clone(),
            s.clone(),
            format.clone(),
            ctx.clone(),
        );
        let db = db.to_string();
        choose.connect_clicked(move |_| {
            let f = selected(&format);
            let name = format!(
                "{db}-{}.{}",
                chrono::Local::now().format("%Y%m%d-%H%M"),
                f.extension()
            );
            let picker = gtk::FileDialog::builder()
                .title("Export To")
                .initial_name(name)
                .modal(true)
                .build();
            if let Some(dir) = start_folder() {
                picker.set_initial_folder(Some(&dir));
            }
            let (dest, file, s, window) = (dest.clone(), file.clone(), s.clone(), ctx.window());
            glib::spawn_future_local(async move {
                if let Ok(Some(p)) = picker.save_future(window.as_ref()).await.map(|f| f.path()) {
                    file.set_subtitle(&glib_escape(&p.display().to_string()));
                    *dest.borrow_mut() = Some(p);
                    s.action.set_sensitive(true);
                }
            });
        });
    }
    {
        let (s2, ctx) = (s.clone(), ctx.clone());
        let db = db.to_string();
        s.action.connect_clicked(move |_| {
            let Some(path) = dest.borrow().clone() else {
                return;
            };
            let f = selected(&format);
            s2.busy(true, &format!("Exporting '{db}'…"));
            let (conn, driver, db2) = (ctx.conn.clone(), ctx.driver.clone(), db.clone());
            let (s3, ctx2) = (s2.clone(), ctx.clone());
            runtime::spawn(
                async move { transfer::export(&conn, driver, &db2, f, &path).await },
                move |result| match result {
                    Ok(summary) => {
                        s3.busy(false, "");
                        s3.dialog.close();
                        ctx2.toast(summary);
                    }
                    Err(e) => s3.failed(&e),
                },
            );
        });
    }
    s.dialog.present(ctx.window().as_ref());
}

/// `on_done` runs after a successful import (to refresh the tree).
pub fn present_import(ctx: &Rc<Ctx>, db: Option<&str>, on_done: Rc<dyn Fn()>) {
    if let Some(why) = transfer::unavailable(&ctx.conn) {
        ctx.toast(why);
        return;
    }
    let formats = Format::for_kind(&ctx.conn.kind);
    let s = Rc::new(shell("Import Database", "Import", false));
    let group = adw::PreferencesGroup::builder()
        .title(glib_escape(&ctx.conn.name))
        .description(transfer::note(&ctx.conn.kind, false))
        .build();
    let (file, choose) = file_row("File");
    let format = format_row(formats);
    let target = adw::EntryRow::builder()
        .title("Into database")
        .text(
            db.or(transfer::default_target(&ctx.conn.kind))
                .unwrap_or_default(),
        )
        .build();
    let replace = adw::SwitchRow::builder()
        .title("Replace existing database")
        .subtitle("A database with this name is dropped or overwritten first. Without this, a .bak needs a new name, and scripts and archives are added to what is there.")
        .build();
    group.add(&file);
    group.add(&format);
    group.add(&target);
    group.add(&replace);
    s.set_form(&group);

    let src: Rc<RefCell<Option<PathBuf>>> = Rc::default();
    let selected = move |row: &adw::ComboRow| formats[row.selected() as usize % formats.len()];
    let validate = {
        let (s, src, target) = (s.clone(), src.clone(), target.clone());
        Rc::new(move || {
            s.action
                .set_sensitive(src.borrow().is_some() && !target.text().trim().is_empty());
        })
    };
    {
        let v = validate.clone();
        target.connect_changed(move |_| v());
    }
    {
        let s = s.clone();
        replace.connect_active_notify(move |r| {
            if r.is_active() {
                s.action.remove_css_class("suggested-action");
                s.action.add_css_class("destructive-action");
            } else {
                s.action.remove_css_class("destructive-action");
                s.action.add_css_class("suggested-action");
            }
        });
    }
    {
        let (src, file, format, target, ctx, v) = (
            src.clone(),
            file.clone(),
            format.clone(),
            target.clone(),
            ctx.clone(),
            validate.clone(),
        );
        choose.connect_clicked(move |_| {
            let filter = gtk::FileFilter::new();
            filter.set_name(Some("Database exports"));
            for f in formats {
                filter.add_suffix(f.extension().rsplit('.').next().unwrap_or_default());
            }
            filter.add_suffix("backup");
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            filters.append(&filter);
            let all = gtk::FileFilter::new();
            all.set_name(Some("All files"));
            all.add_pattern("*");
            filters.append(&all);
            let picker = gtk::FileDialog::builder()
                .title("Import From")
                .filters(&filters)
                .modal(true)
                .build();
            if let Some(dir) = start_folder() {
                picker.set_initial_folder(Some(&dir));
            }
            let (src, file, format, target, kind, v, window) = (
                src.clone(),
                file.clone(),
                format.clone(),
                target.clone(),
                ctx.conn.kind.clone(),
                v.clone(),
                ctx.window(),
            );
            glib::spawn_future_local(async move {
                let Ok(Some(p)) = picker.open_future(window.as_ref()).await.map(|f| f.path())
                else {
                    return;
                };
                file.set_subtitle(&glib_escape(&p.display().to_string()));
                if let Some(f) = Format::guess(&kind, &p)
                    && let Some(i) = formats.iter().position(|x| *x == f)
                {
                    format.set_selected(i as u32);
                }
                if target.text().trim().is_empty() {
                    // `AppDB-20250101-1200.bak` → `AppDB`
                    let name = p.file_name().unwrap_or_default().to_string_lossy();
                    let stem = name.split('.').next().unwrap_or_default();
                    let stem = match stem.rsplit_once('-') {
                        Some((a, b)) if b.len() == 4 && b.chars().all(|c| c.is_ascii_digit()) => {
                            a.rsplit_once('-').map_or(a, |(x, _)| x)
                        }
                        _ => stem,
                    };
                    target.set_text(stem);
                }
                *src.borrow_mut() = Some(p);
                v();
            });
        });
    }
    {
        let (s2, ctx) = (s.clone(), ctx.clone());
        s.action.connect_clicked(move |_| {
            let Some(path) = src.borrow().clone() else {
                return;
            };
            let f = selected(&format);
            let name = target.text().trim().to_string();
            let replace = replace.is_active();
            let run = {
                let (s2, ctx, on_done, path, name) = (
                    s2.clone(),
                    ctx.clone(),
                    on_done.clone(),
                    path.clone(),
                    name.clone(),
                );
                move || {
                    s2.busy(true, &format!("Importing into '{name}'…"));
                    let (conn, driver) = (ctx.conn.clone(), ctx.driver.clone());
                    let (s3, ctx2, on_done) = (s2.clone(), ctx.clone(), on_done.clone());
                    let (path, name) = (path.clone(), name.clone());
                    runtime::spawn(
                        async move { transfer::import(&conn, driver, &path, f, &name, replace).await },
                        move |result| match result {
                            Ok(summary) => {
                                s3.busy(false, "");
                                s3.dialog.close();
                                ctx2.toast(summary);
                                on_done();
                            }
                            Err(e) => s3.failed(&e),
                        },
                    );
                }
            };
            if !replace {
                run();
                return;
            }
            let confirm = adw::AlertDialog::builder()
                .heading(format!("Replace database '{name}'?"))
                .body(format!(
                    "If '{name}' exists on {}, it is dropped or overwritten with the contents of {}. This cannot be undone.",
                    ctx.conn.name,
                    path.file_name().unwrap_or_default().to_string_lossy()
                ))
                .build();
            confirm.add_responses(&[("cancel", "Cancel"), ("replace", "Replace")]);
            confirm.set_response_appearance("replace", adw::ResponseAppearance::Destructive);
            confirm.set_default_response(Some("cancel"));
            confirm.set_close_response("cancel");
            confirm.connect_response(None, move |_, r| {
                if r == "replace" {
                    run();
                }
            });
            confirm.present(Some(&s2.dialog));
        });
    }
    s.dialog.present(ctx.window().as_ref());
}
