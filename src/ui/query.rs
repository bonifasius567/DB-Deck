//! "Query" tab: database picker, editor and result grid.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use super::editor::Editor;
use super::{Ctx, dim_label, icon_button};
use crate::model::QueryResult;
use crate::runtime;

pub struct QueryPage {
    pub widget: gtk::Paned,
    ctx: Rc<Ctx>,
    code: Editor,
    /// Database (or Redis db index) the editor runs against.
    db: DbPicker,
    run_button: gtk::Button,
    spinner: gtk::Spinner,
    status: gtk::Label,
    result_stack: gtk::Stack,
    result_scroll: gtk::ScrolledWindow,
    message: gtk::Label,
    last: RefCell<Option<QueryResult>>,
    running: std::cell::Cell<bool>,
    /// Bumped for every suggestion reload, so a slow older one cannot win.
    completion_gen: std::cell::Cell<u64>,
}

impl QueryPage {
    pub fn new(ctx: Rc<Ctx>) -> Rc<Self> {
        // ── editor ──────────────────────────────────────────────
        let top = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.add_css_class("toolbar-row");

        let db = DbPicker::new(ctx.conn.database.clone().filter(|d| !d.trim().is_empty()));
        if let Some(label) = ctx.driver.context_label() {
            db.dropdown
                .set_tooltip_text(Some(&format!("{label} the command runs in")));
            bar.append(&dim_label(label));
            bar.append(&db.dropdown);
        }

        let hint = dim_label(ctx.driver.query_hint());
        hint.set_hexpand(true);
        hint.set_ellipsize(gtk::pango::EllipsizeMode::End);
        hint.set_margin_start(6);
        bar.append(&hint);

        let spinner = gtk::Spinner::new();
        bar.append(&spinner);
        let run_button = gtk::Button::builder()
            .label("Run")
            .tooltip_text("Run (Ctrl+Enter / F5)")
            .build();
        run_button.add_css_class("suggested-action");
        bar.append(&run_button);
        top.append(&bar);

        let code = Editor::new(ctx.driver.syntax());
        let editor = code.view.clone();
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
        let status = dim_label("No results yet");
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let copy = icon_button("edit-copy-symbolic", "Copy results (TSV)");
        let save = icon_button("document-save-symbolic", "Save results as TSV");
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
            code,
            db,
            run_button,
            spinner,
            status,
            result_stack,
            result_scroll,
            message,
            last: RefCell::new(None),
            running: std::cell::Cell::new(false),
            completion_gen: std::cell::Cell::new(0),
        });

        let t = this.clone();
        this.run_button.connect_clicked(move |_| t.run());
        // Suggestions follow the chosen database.
        let weak = Rc::downgrade(&this);
        this.db.dropdown.connect_selected_notify(move |_| {
            if let Some(t) = weak.upgrade()
                && !t.db.filling.get()
            {
                t.load_completions();
            }
        });
        this.load_databases();
        this.load_completions();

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
                t.ctx.toast("Results copied to the clipboard");
            }
        });
        let t = this.clone();
        save.connect_clicked(move |_| {
            let t = t.clone();
            glib::spawn_future_local(async move { t.save_tsv().await });
        });
        this
    }

    pub fn text(&self) -> String {
        let (start, end) = self.code.buffer.bounds();
        self.code.buffer.text(&start, &end, false).to_string()
    }

    /// Fetch the schema objects to suggest (tables, columns, keys, ...) for
    /// the current context. Failures are ignored: keywords still work.
    fn load_completions(self: &Rc<Self>) {
        if self.ctx.driver.syntax() == crate::completion::Syntax::Plain {
            return;
        }
        let generation = self.completion_gen.get() + 1;
        self.completion_gen.set(generation);
        let driver = self.ctx.driver.clone();
        let db = self.current_db();
        let weak = Rc::downgrade(self);
        runtime::spawn(
            async move { driver.completions(db.as_deref()).await },
            move |result| {
                if let Some(t) = weak.upgrade()
                    && t.completion_gen.get() == generation
                    && let Ok(objects) = result
                {
                    t.code.set_objects(objects);
                }
            },
        );
    }

    /// Fill the database dropdown from the server (the databases the tree shows).
    fn load_databases(self: &Rc<Self>) {
        if self.ctx.driver.context_label().is_none() {
            return;
        }
        let driver = self.ctx.driver.clone();
        let weak = Rc::downgrade(self);
        runtime::spawn(
            async move {
                let nodes = driver.browse(&[]).await?;
                Ok::<_, anyhow::Error>(
                    nodes
                        .into_iter()
                        .filter(|n| n.kind == crate::model::NodeKind::Database)
                        .map(|n| {
                            let value = driver
                                .context_of(&n.path)
                                .unwrap_or_else(|| n.label.clone());
                            (value, n.label)
                        })
                        .collect::<Vec<_>>(),
                )
            },
            move |result| {
                if let Some(t) = weak.upgrade()
                    && let Ok(items) = result
                {
                    t.db.set_items(items);
                }
            },
        );
    }

    /// Selected database / db index, `None` for the connection's default.
    pub fn current_db(&self) -> Option<String> {
        self.db.selected()
    }

    /// Put `text` in the editor (and optionally switch database) without running it.
    pub fn set_text(&self, database: Option<String>, text: &str) {
        if let Some(db) = database {
            self.db.select(&db);
        }
        self.code.buffer.set_text(text);
        self.code
            .buffer
            .place_cursor(&self.code.buffer.start_iter());
    }

    /// Debug helper: put the cursor at character `offset` and open the suggestion popup.
    #[cfg(debug_assertions)]
    pub fn show_completion_at(&self, offset: i32) {
        use sourceview5::prelude::*;
        self.code
            .buffer
            .place_cursor(&self.code.buffer.iter_at_offset(offset));
        self.code.view.grab_focus();
        self.code.view.completion().show();
    }

    pub fn focus_editor(&self) {
        self.code.view.grab_focus();
    }

    /// Put `text` in the editor (and optionally switch database), then run it.
    pub fn run_text(self: &Rc<Self>, database: Option<String>, text: &str) {
        if let Some(db) = database {
            self.db.select(&db);
        }
        self.code.buffer.set_text(text);
        self.run();
    }

    /// Run the selection if there is one, else the whole editor.
    pub fn run(self: &Rc<Self>) {
        if self.running.get() {
            return;
        }
        let text = match self.code.buffer.selection_bounds() {
            Some((a, b)) => self.code.buffer.text(&a, &b, false).to_string(),
            None => self.text(),
        };
        if text.trim().is_empty() {
            return;
        }
        self.running.set(true);
        self.run_button.set_sensitive(false);
        self.spinner.start();
        self.status.set_text("Running…");
        let changes_schema = changes_schema(self.ctx.driver.syntax(), &text);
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
                    Ok(r) => {
                        this.show(r, elapsed);
                        if changes_schema {
                            this.load_databases();
                            this.load_completions();
                        }
                    }
                    Err(e) => this.show_error(&e, elapsed),
                }
            },
        );
    }

    fn show_error(&self, e: &anyhow::Error, elapsed: Duration) {
        self.status
            .set_text(&format!("Failed · {}", fmt_elapsed(elapsed)));
        self.message.set_text(&format!("{e:#}"));
        self.message.add_css_class("error-text");
        self.result_stack.set_visible_child_name("message");
        self.last.replace(None);
    }

    fn show(&self, r: QueryResult, elapsed: Duration) {
        let cut = if r.truncated {
            " — truncated, change row_limit in config.toml"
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
            self.ctx.toast("There are no results to save yet");
            return;
        };
        let name = format!(
            "{}-{}.tsv",
            self.ctx.conn.id,
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        );
        if let Some(path) = super::actions::ask_save_path(&self.ctx, &name).await {
            match std::fs::write(&path, tsv) {
                Ok(()) => self.ctx.toast(format!("Saved: {}", path.display())),
                Err(e) => self.ctx.error(&e.into()),
            }
        }
    }
}

/// Dropdown of databases. Each item has a value passed to the driver and a
/// label; the empty value means "the connection's default".
struct DbPicker {
    dropdown: gtk::DropDown,
    labels: gtk::StringList,
    values: RefCell<Vec<String>>,
    /// True while the list is rebuilt, so selection changes are not reported.
    filling: std::cell::Cell<bool>,
}

impl DbPicker {
    fn new(current: Option<String>) -> Self {
        let labels = gtk::StringList::new(&[]);
        let dropdown = gtk::DropDown::builder()
            .model(&labels)
            .enable_search(true)
            .expression(gtk::PropertyExpression::new(
                gtk::StringObject::static_type(),
                None::<gtk::Expression>,
                "string",
            ))
            .build();
        let picker = Self {
            dropdown,
            labels,
            values: RefCell::new(Vec::new()),
            filling: std::cell::Cell::new(false),
        };
        let (value, label) = match current {
            Some(d) => (d.clone(), d),
            None => (String::new(), "Default".to_string()),
        };
        picker.set_items(vec![(value, label)]);
        picker
    }

    fn selected(&self) -> Option<String> {
        let i = self.dropdown.selected() as usize;
        self.values
            .borrow()
            .get(i)
            .filter(|v| !v.is_empty())
            .cloned()
    }

    /// Replace the items, keeping the current selection (added if missing).
    fn set_items(&self, items: Vec<(String, String)>) {
        let keep = self.selected().unwrap_or_default();
        let mut items = items;
        if !items.iter().any(|(v, _)| *v == keep) {
            let label = if keep.is_empty() {
                "Default".to_string()
            } else {
                keep.clone()
            };
            items.insert(0, (keep.clone(), label));
        }
        self.filling.set(true);
        let labels: Vec<&str> = items.iter().map(|(_, l)| l.as_str()).collect();
        self.labels.splice(0, self.labels.n_items(), &labels);
        let index = items.iter().position(|(v, _)| *v == keep).unwrap_or(0);
        *self.values.borrow_mut() = items.into_iter().map(|(v, _)| v).collect();
        self.dropdown.set_selected(index as u32);
        self.filling.set(false);
    }

    /// Select `value`, adding it to the list when unknown.
    fn select(&self, value: &str) {
        let index = self.values.borrow().iter().position(|v| v == value);
        match index {
            Some(i) => self.dropdown.set_selected(i as u32),
            None => {
                self.values.borrow_mut().push(value.to_string());
                self.labels.append(value);
                self.dropdown.set_selected(self.labels.n_items() - 1);
            }
        }
    }
}

/// Whether running `text` may add or remove objects worth suggesting.
fn changes_schema(syntax: crate::completion::Syntax, text: &str) -> bool {
    use crate::completion::Syntax;
    let words: &[&str] = match syntax {
        Syntax::Redis => &[
            "set", "mset", "hset", "lpush", "rpush", "sadd", "zadd", "xadd", "del", "rename",
            "flushdb", "flushall", "expire",
        ],
        Syntax::Mongo => &["create", "drop", "insert", "renameCollection"],
        Syntax::Kafka => &["create-topic", "delete-topic"],
        _ => &["create", "alter", "drop", "rename"],
    };
    text.split(|c: char| !c.is_alphanumeric() && c != '-')
        .any(|w| words.iter().any(|k| w.eq_ignore_ascii_case(k)))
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
    view.append_column(&row_number_column(r.rows.len()));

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
        // A fixed width keeps every column at its own size: resizing one never
        // squeezes the others, and the grid scrolls horizontally instead.
        column.set_fixed_width(initial_width(title, r.rows.iter().map(|row| row.get(i))));
        view.append_column(&column);
    }
    view
}

/// The leading "#" column: each row's 1-based position in the result.
fn row_number_column(rows: usize) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        let label = gtk::Label::builder().xalign(1.0).single_line_mode(true).build();
        label.add_css_class("cell");
        label.add_css_class("row-number");
        item.set_child(Some(&label));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        let label = item.child().and_downcast::<gtk::Label>().expect("label");
        label.set_text(&(item.position() + 1).to_string());
    });
    let column = gtk::ColumnViewColumn::new(Some("#"), Some(factory));
    let digits = rows.max(1).to_string().len() as i32;
    column.set_fixed_width((digits * 8 + 24).max(40));
    column.set_resizable(true);
    column
}

/// Starting width of a result column, estimated from its header and first rows.
fn initial_width<'a>(title: &str, values: impl Iterator<Item = Option<&'a String>>) -> i32 {
    const CHAR_PX: usize = 8;
    const PADDING_PX: usize = 28;
    let chars = values
        .take(200)
        .flatten()
        .map(|v| v.chars().take(60).count())
        .chain(std::iter::once(title.chars().count()))
        .max()
        .unwrap_or(0);
    (chars * CHAR_PX + PADDING_PX).clamp(80, 480) as i32
}
