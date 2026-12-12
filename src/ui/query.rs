//! "Query" tab: editor, snippets and result grid.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use super::{Ctx, dim_label, icon_button};
use crate::model::QueryResult;
use crate::runtime;

pub struct QueryPage {
    pub widget: gtk::Paned,
    ctx: Rc<Ctx>,
    buffer: gtk::TextBuffer,
    editor: gtk::TextView,
    db_entry: gtk::Entry,
    run_button: gtk::Button,
    spinner: gtk::Spinner,
    status: gtk::Label,
    result_stack: gtk::Stack,
    result_scroll: gtk::ScrolledWindow,
    message: gtk::Label,
    last: RefCell<Option<QueryResult>>,
    running: std::cell::Cell<bool>,
}

impl QueryPage {
    pub fn new(ctx: Rc<Ctx>) -> Rc<Self> {
        // ── editor ──────────────────────────────────────────────
        let top = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.add_css_class("toolbar-row");

        let db_entry = gtk::Entry::builder()
            .text(ctx.conn.database.clone().unwrap_or_default())
            .width_chars(14)
            .build();
        if let Some(label) = ctx.driver.context_label() {
            db_entry.set_placeholder_text(Some(label));
            db_entry.set_tooltip_text(Some(&format!("{label} tempat perintah dijalankan")));
            bar.append(&dim_label(label));
            bar.append(&db_entry);
        }

        let snippets = gtk::MenuButton::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("view-list-bullet-symbolic")
                    .label("Snippet")
                    .build(),
            )
            .tooltip_text("Snippet dari config.toml")
            .build();
        snippets.add_css_class("flat");
        bar.append(&snippets);

        let hint = dim_label(ctx.driver.query_hint());
        hint.set_hexpand(true);
        hint.set_ellipsize(gtk::pango::EllipsizeMode::End);
        hint.set_margin_start(6);
        bar.append(&hint);

        let spinner = gtk::Spinner::new();
        bar.append(&spinner);
        let run_button = gtk::Button::builder()
            .label("Jalankan")
            .tooltip_text("Jalankan (Ctrl+Enter / F5)")
            .build();
        run_button.add_css_class("suggested-action");
        bar.append(&run_button);
        top.append(&bar);

        let editor = gtk::TextView::builder()
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(10)
            .bottom_margin(10)
            .left_margin(12)
            .right_margin(12)
            .accepts_tab(false)
            .build();
        editor.add_css_class("query-editor");
        let buffer = editor.buffer();
        top.append(
            &gtk::ScrolledWindow::builder()
                .child(&editor)
                .vexpand(true)
                .build(),
        );

        // ── results ─────────────────────────────────────────────
        let bottom = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let rbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        rbar.add_css_class("toolbar-row");
        let status = dim_label("Belum ada hasil");
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let copy = icon_button("edit-copy-symbolic", "Salin hasil (TSV)");
        let save = icon_button("document-save-symbolic", "Simpan hasil sebagai TSV");
        rbar.append(&status);
        rbar.append(&copy);
        rbar.append(&save);
        bottom.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        bottom.append(&rbar);

        let message = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .xalign(0.0)
            .yalign(0.0)
            .margin_start(16)
            .margin_end(16)
            .margin_top(12)
            .build();
        let message_scroll = gtk::ScrolledWindow::builder().child(&message).build();
        let result_scroll = gtk::ScrolledWindow::new();
        let result_stack = gtk::Stack::builder().vexpand(true).build();
        result_stack.add_named(&message_scroll, Some("message"));
        result_stack.add_named(&result_scroll, Some("table"));
        bottom.append(&result_stack);

        let widget = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(&top)
            .end_child(&bottom)
            .position(200)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .build();

        let this = Rc::new(Self {
            widget,
            ctx,
            buffer,
            editor: editor.clone(),
            db_entry,
            run_button,
            spinner,
            status,
            result_stack,
            result_scroll,
            message,
            last: RefCell::new(None),
            running: std::cell::Cell::new(false),
        });

        this.build_snippets(&snippets);

        let t = this.clone();
        this.run_button.connect_clicked(move |_| t.run());
        let t = this.clone();
        this.db_entry.connect_activate(move |_| t.run());

        let keys = gtk::EventControllerKey::new();
        let t = this.clone();
        keys.connect_key_pressed(move |_, key, _, mods| {
            let ctrl_enter = mods.contains(gdk::ModifierType::CONTROL_MASK)
                && matches!(key, gdk::Key::Return | gdk::Key::KP_Enter);
            if ctrl_enter || key == gdk::Key::F5 {
                t.run();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        editor.add_controller(keys);

        let t = this.clone();
        copy.connect_clicked(move |b| {
            if let Some(r) = t.last.borrow().as_ref() {
                b.clipboard().set_text(&r.to_tsv());
                t.ctx.toast("Hasil disalin ke clipboard");
            }
        });
        let t = this.clone();
        save.connect_clicked(move |_| {
            let t = t.clone();
            glib::spawn_future_local(async move { t.save_tsv().await });
        });
        this
    }

    fn build_snippets(&self, button: &gtk::MenuButton) {
        let snippets = self.ctx.conn.snippets.clone();
        if snippets.is_empty() {
            button.set_visible(false);
            return;
        }
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.add_css_class("boxed-list-separate");
        for s in &snippets {
            let row = adw::ActionRow::builder()
                .title(&s.label)
                .activatable(true)
                .build();
            row.set_subtitle(&super::glib_escape(
                &s.text
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(60)
                    .collect::<String>(),
            ));
            list.append(&row);
        }
        let popover = gtk::Popover::builder().child(&list).build();
        button.set_popover(Some(&popover));
        let buffer = self.buffer.clone();
        list.connect_row_activated(move |_, row| {
            if let Some(s) = snippets.get(row.index() as usize) {
                buffer.set_text(&s.text);
            }
            popover.popdown();
        });
    }

    pub fn text(&self) -> String {
        let (start, end) = self.buffer.bounds();
        self.buffer.text(&start, &end, false).to_string()
    }

    /// Context field (database / db index), `None` if empty.
    pub fn current_db(&self) -> Option<String> {
        let t = self.db_entry.text().trim().to_string();
        (!t.is_empty()).then_some(t)
    }

    /// Put `text` in the editor (and optionally switch database) without running it.
    pub fn set_text(&self, database: Option<String>, text: &str) {
        if let Some(db) = database {
            self.db_entry.set_text(&db);
        }
        self.buffer.set_text(text);
        self.buffer.place_cursor(&self.buffer.start_iter());
    }

    pub fn focus_editor(&self) {
        self.editor.grab_focus();
    }

    /// Put `text` in the editor (and optionally switch database), then run it.
    pub fn run_text(self: &Rc<Self>, database: Option<String>, text: &str) {
        if let Some(db) = database {
            self.db_entry.set_text(&db);
        }
        self.buffer.set_text(text);
        self.run();
    }

    /// Run the selection if there is one, else the whole editor.
    pub fn run(self: &Rc<Self>) {
        if self.running.get() {
            return;
        }
        let text = match self.buffer.selection_bounds() {
            Some((a, b)) => self.buffer.text(&a, &b, false).to_string(),
            None => self.text(),
        };
        if text.trim().is_empty() {
            return;
        }
        self.running.set(true);
        self.run_button.set_sensitive(false);
        self.spinner.start();
        self.status.set_text("Menjalankan…");
        let driver = self.ctx.driver.clone();
        let db = self.current_db();
        let this = self.clone();
        runtime::spawn(
            async move {
                let start = Instant::now();
                let r = driver.execute(db.as_deref(), &text).await;
                (r, start.elapsed())
            },
            move |(result, elapsed)| {
                this.running.set(false);
                this.run_button.set_sensitive(true);
                this.spinner.stop();
                match result {
                    Ok(r) => this.show(r, elapsed),
                    Err(e) => this.show_error(&e, elapsed),
                }
            },
        );
    }

    fn show_error(&self, e: &anyhow::Error, elapsed: Duration) {
        self.status
            .set_text(&format!("Gagal · {}", fmt_elapsed(elapsed)));
        self.message.set_text(&format!("{e:#}"));
        self.message.add_css_class("error-text");
        self.result_stack.set_visible_child_name("message");
        self.last.replace(None);
    }

    fn show(&self, r: QueryResult, elapsed: Duration) {
        let cut = if r.truncated {
            " — dipotong, ubah row_limit di config.toml"
        } else {
            ""
        };
        self.status
            .set_text(&format!("{}{cut} · {}", r.message, fmt_elapsed(elapsed)));
        self.message.remove_css_class("error-text");
        if r.columns.is_empty() {
            self.message.set_text(&r.message);
            self.result_stack.set_visible_child_name("message");
        } else {
            self.result_scroll.set_child(Some(&result_grid(&r)));
            self.result_stack.set_visible_child_name("table");
        }
        self.last.replace(Some(r));
    }

    async fn save_tsv(&self) {
        let Some(tsv) = self.last.borrow().as_ref().map(QueryResult::to_tsv) else {
            self.ctx.toast("Belum ada hasil untuk disimpan");
            return;
        };
        let name = format!(
            "{}-{}.tsv",
            self.ctx.conn.id,
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        );
        if let Some(path) = super::actions::ask_save_path(&self.ctx, &name).await {
            match std::fs::write(&path, tsv) {
                Ok(()) => self.ctx.toast(format!("Tersimpan: {}", path.display())),
                Err(e) => self.ctx.error(&e.into()),
            }
        }
    }
}

fn fmt_elapsed(d: Duration) -> String {
    if d.as_secs() >= 1 {
        format!("{:.2} s", d.as_secs_f64())
    } else {
        format!("{} ms", d.as_millis())
    }
}

/// Build a ColumnView for a result. Rows are `Rc<Vec<String>>` in BoxedAnyObjects.
pub(super) fn result_grid(r: &QueryResult) -> gtk::ColumnView {
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let rows: Vec<glib::BoxedAnyObject> = r
        .rows
        .iter()
        .map(|row| glib::BoxedAnyObject::new(Rc::new(row.clone())))
        .collect();
    store.extend_from_slice(&rows);

    let view = gtk::ColumnView::new(Some(gtk::MultiSelection::new(Some(store))));
    view.add_css_class("data-table");
    view.set_show_row_separators(true);
    view.set_show_column_separators(true);
    view.set_reorderable(true);

    for (i, title) in r.columns.iter().enumerate() {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
            let label = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(60)
                .single_line_mode(true)
                .build();
            label.add_css_class("cell");
            item.set_child(Some(&label));
        });
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
            let label = item.child().and_downcast::<gtk::Label>().expect("label");
            let Some(obj) = item.item().and_downcast::<glib::BoxedAnyObject>() else {
                return;
            };
            let row = obj.borrow::<Rc<Vec<String>>>();
            let value = row.get(i).map(String::as_str).unwrap_or("");
            let one_line: String = value
                .chars()
                .take(500)
                .map(|c| if c == '\n' { '⏎' } else { c })
                .collect();
            label.set_text(&one_line);
            if value == "NULL" || value == "(nil)" {
                label.add_css_class("null");
            } else {
                label.remove_css_class("null");
            }
            label.set_tooltip_text((value.chars().count() > 60).then_some(value));
        });
        let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
        column.set_resizable(true);
        view.append_column(&column);
    }
    view
}
