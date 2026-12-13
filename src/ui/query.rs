//! "Query" tab: database picker, editor and result grid.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use super::editor::Editor;
use super::find::FindBar;
use super::{Ctx, dim_label, icon_button};
use crate::beautify;
use crate::completion::Syntax;
use crate::model::QueryResult;
use crate::runtime;

/// Below this page width (in sp) the text tools move into the overflow menu;
/// below the narrow one the icon buttons follow. A database picker adds to both.
const MEDIUM_WIDTH: f64 = 820.0;
const NARROW_WIDTH: f64 = 500.0;
const DB_PICKER_WIDTH: f64 = 220.0;

/// A titled group of (keys, what they do) for the shortcut list.
type ShortcutGroup = (&'static str, Vec<(&'static str, &'static str)>);
type ShortcutGroups = Vec<ShortcutGroup>;
/// Below this the find bar stacks its buttons under the search box.
const FIND_NARROW_WIDTH: f64 = 640.0;

pub struct QueryPage {
    /// Adapts the toolbar, find bar and shortcut list to the page width.
    pub widget: adw::BreakpointBin,
    ctx: Rc<Ctx>,
    code: Editor,
    find: Rc<FindBar>,
    shortcuts: gtk::MenuButton,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    overflow: gtk::MenuButton,
    /// Database (or Redis db index) the editor runs against.
    db: DbPicker,
    run_button: gtk::Button,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    snippets: gtk::MenuButton,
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
        let db_label = ctx.driver.context_label().map(|label| {
            db.dropdown
                .set_tooltip_text(Some(&format!("{label} the command runs in")));
            let l = dim_label(label);
            bar.append(&l);
            bar.append(&db.dropdown);
            l
        });

        // ── tools ───────────────────────────────────────────────
        let syntax = ctx.driver.syntax();
        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        tools.set_margin_start(6);
        let snippets = gtk::MenuButton::builder()
            .label("Snippets")
            .tooltip_text("Insert a ready-made query")
            .build();
        snippets.add_css_class("flat");
        let snippet_list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let popover = gtk::Popover::builder()
            .child(
                &gtk::ScrolledWindow::builder()
                    .child(&snippet_list)
                    .hscrollbar_policy(gtk::PolicyType::Never)
                    .propagate_natural_height(true)
                    .max_content_height(420)
                    .build(),
            )
            .build();
        popover.add_css_class("menu");
        snippets.set_popover(Some(&popover));
        snippets.set_visible(!ctx.driver.snippets().is_empty());
        let beautify_button = gtk::Button::builder()
            .label("Beautify")
            .tooltip_text("Format the selection or the whole query (Ctrl+Shift+F)")
            .visible(beautify::can_beautify(syntax))
            .build();
        let comment_button = gtk::Button::builder()
            .label("Comment")
            .tooltip_text("Comment or uncomment the selected lines (Ctrl+/)")
            .visible(beautify::comment_prefix(syntax).is_some())
            .build();
        let explain_button = gtk::Button::builder()
            .label("Explain")
            .tooltip_text("Show the query plan of the selection or the whole query, without running it")
            .visible(ctx.driver.can_explain())
            .build();
        for b in [&beautify_button, &comment_button, &explain_button] {
            b.add_css_class("flat");
        }
        tools.append(&snippets);
        tools.append(&beautify_button);
        tools.append(&comment_button);
        tools.append(&explain_button);
        bar.append(&tools);
        // Holds whatever no longer fits on narrow pages.
        let overflow = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("More tools")
            .visible(false)
            .build();
        overflow.add_css_class("flat");
        bar.append(&overflow);

        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        bar.append(&spacer);
        let undo_button = icon_button("edit-undo-symbolic", "Undo (Ctrl+Z)");
        let redo_button = icon_button("edit-redo-symbolic", "Redo (Ctrl+Shift+Z / Ctrl+Y)");
        let find_button = icon_button("edit-find-symbolic", "Find and replace (Ctrl+F / Ctrl+H)");
        bar.append(&undo_button);
        bar.append(&redo_button);
        bar.append(&find_button);
        let separator = gtk::Separator::new(gtk::Orientation::Vertical);
        bar.append(&separator);
        let open_button = icon_button("document-open-symbolic", "Open a query file (Ctrl+O)");
        let save_button = icon_button("document-save-symbolic", "Save the query to a file (Ctrl+S)");
        let clear_button = icon_button("edit-clear-all-symbolic", "Clear the editor");
        bar.append(&open_button);
        bar.append(&save_button);
        bar.append(&clear_button);
        let shortcuts = gtk::MenuButton::builder()
            .icon_name("input-keyboard-symbolic")
            .tooltip_text("Keyboard shortcuts (Ctrl+?)")
            .build();
        shortcuts.add_css_class("flat");
        bar.append(&shortcuts);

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
        code.buffer
            .bind_property("can-undo", &undo_button, "sensitive")
            .sync_create()
            .build();
        code.buffer
            .bind_property("can-redo", &redo_button, "sensitive")
            .sync_create()
            .build();
        let find = FindBar::new(&code.view, &code.buffer);
        top.append(&find.widget);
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

        let paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(&top)
            .end_child(&bottom)
            .position(200)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .build();
        let widget = adw::BreakpointBin::builder()
            .child(&paned)
            .width_request(300)
            .height_request(150)
            .build();

        let this = Rc::new(Self {
            widget,
            ctx,
            code,
            find,
            shortcuts: shortcuts.clone(),
            overflow: overflow.clone(),
            db,
            run_button,
            snippets: snippets.clone(),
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
        for (label, text) in this.ctx.driver.snippets() {
            let item = gtk::Button::builder().build();
            item.add_css_class("flat");
            item.set_child(Some(&gtk::Label::builder().label(label).xalign(0.0).build()));
            let (t, popover) = (this.clone(), popover.clone());
            item.connect_clicked(move |_| {
                popover.popdown();
                t.insert_snippet(text);
            });
            snippet_list.append(&item);
        }
        let t = this.clone();
        beautify_button.connect_clicked(move |_| t.beautify());
        let t = this.clone();
        comment_button.connect_clicked(move |_| t.toggle_comment());
        let t = this.clone();
        explain_button.connect_clicked(move |_| t.explain());
        let t = this.clone();
        open_button.connect_clicked(move |_| t.open_file());
        let t = this.clone();
        save_button.connect_clicked(move |_| t.save_file());
        let t = this.clone();
        undo_button.connect_clicked(move |_| t.code.undo());
        let t = this.clone();
        redo_button.connect_clicked(move |_| t.code.redo());
        let t = this.clone();
        find_button.connect_clicked(move |_| {
            if t.find.is_open() {
                t.find.hide();
            } else {
                t.find.show(false);
            }
        });
        let shortcut_list = shortcuts_list(&this.shortcut_groups());
        shortcuts.set_popover(Some(
            &gtk::Popover::builder()
                .child(
                    &gtk::ScrolledWindow::builder()
                        .child(&shortcut_list)
                        .hscrollbar_policy(gtk::PolicyType::Never)
                        .propagate_natural_height(true)
                        .propagate_natural_width(true)
                        .max_content_height(560)
                        .build(),
                )
                .build(),
        ));

        // ── narrow pages ────────────────────────────────────────
        this.add_actions();
        let text_tools: Vec<gtk::Widget> = [
            snippets.upcast_ref::<gtk::Widget>(),
            beautify_button.upcast_ref(),
            comment_button.upcast_ref(),
            explain_button.upcast_ref(),
        ]
        .into_iter()
        .filter(|w| w.is_visible())
        .cloned()
        .collect();
        let icon_tools: Vec<gtk::Widget> = [
            undo_button.upcast_ref::<gtk::Widget>(),
            redo_button.upcast_ref(),
            find_button.upcast_ref(),
            separator.upcast_ref(),
            open_button.upcast_ref(),
            save_button.upcast_ref(),
            clear_button.upcast_ref(),
            shortcuts.upcast_ref(),
        ]
        .into_iter()
        .chain(db_label.as_ref().map(|l| l.upcast_ref()))
        .cloned()
        .collect();
        // Each part folds up below its own width. Only the last matching
        // breakpoint applies, so one is made per width, widest first, each
        // with the setters of every part folded at that width.
        let extra = if db_label.is_some() { DB_PICKER_WIDTH } else { 0.0 };
        let (medium, narrow) = (MEDIUM_WIDTH + extra, NARROW_WIDTH + extra);
        let mut widths = vec![medium, narrow, FIND_NARROW_WIDTH];
        widths.sort_by(|a, b| b.total_cmp(a));
        widths.dedup();
        for width in widths {
            let bp = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
                adw::BreakpointConditionLengthType::MaxWidth,
                width,
                adw::LengthUnit::Sp,
            ));
            if width <= medium {
                let narrow = width <= narrow;
                let hidden = text_tools
                    .iter()
                    .chain(icon_tools.iter().filter(|_| narrow));
                for w in hidden {
                    bp.add_setter(w, "visible", Some(&false.to_value()));
                }
                let menu = this.overflow_menu(narrow);
                bp.add_setter(&overflow, "visible", Some(&(menu.n_items() > 0).to_value()));
                bp.add_setter(&overflow, "menu-model", Some(&menu.to_value()));
                bp.add_setter(&shortcut_list, "orientation", Some(&gtk::Orientation::Vertical.to_value()));
            }
            if width <= FIND_NARROW_WIDTH {
                this.find.add_narrow_setters(&bp);
            }
            this.widget.add_breakpoint(bp);
        }
        // Give the editor room when the find bar opens on a short page.
        let (find_widget, bar_ref) = (this.find.widget.clone(), bar.clone());
        this.find.widget.connect_reveal_child_notify(move |r| {
            if !r.reveals_child() {
                return;
            }
            let width = paned.width();
            let find_height = find_widget
                .child()
                .map_or(0, |c| c.measure(gtk::Orientation::Vertical, width).1);
            let need = bar_ref.height() + find_height + 120;
            let max = paned.height() - 120;
            if paned.position() < need && max > paned.position() {
                paned.set_position(need.min(max));
            }
        });
        let t = this.clone();
        clear_button.connect_clicked(move |_| {
            t.code.buffer.set_text("");
            t.code.view.grab_focus();
        });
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
        // Capture, so these win over the editor's own key bindings.
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let t = this.clone();
        keys.connect_key_pressed(move |_, key, _, mods| t.on_key(key, mods));
        editor.add_controller(keys);
        // Escape closes the find bar, after the suggestion popup had its chance.
        let keys = gtk::EventControllerKey::new();
        let t = this.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape && t.find.is_open() {
                t.find.hide();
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

    /// Editor keyboard shortcuts (listed by [`shortcut_groups`]).
    fn on_key(self: &Rc<Self>, key: gdk::Key, mods: gdk::ModifierType) -> glib::Propagation {
        let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
        let alt = mods.contains(gdk::ModifierType::ALT_MASK);
        let enter = matches!(key, gdk::Key::Return | gdk::Key::KP_Enter);
        match key.to_lower() {
            _ if (ctrl && enter) || key == gdk::Key::F5 => self.run(),
            gdk::Key::F3 if self.find.is_open() && shift => self.find.previous(),
            gdk::Key::F3 if self.find.is_open() => self.find.next(),
            gdk::Key::F3 => self.find.show(false),
            gdk::Key::Up if alt && !ctrl => self.code.move_lines(false),
            gdk::Key::Down if alt && !ctrl => self.code.move_lines(true),
            _ if !ctrl || alt => return glib::Propagation::Proceed,
            gdk::Key::question => self.show_shortcuts(),
            gdk::Key::z if shift => self.code.redo(),
            gdk::Key::z => self.code.undo(),
            gdk::Key::y if !shift => self.code.redo(),
            gdk::Key::f if shift => self.beautify(),
            gdk::Key::f => self.find.show(false),
            gdk::Key::h if !shift => self.find.show(true),
            gdk::Key::g if !shift => self.ask_line(),
            gdk::Key::d if !shift => self.code.duplicate(),
            gdk::Key::k if shift => self.code.delete_lines(),
            gdk::Key::u if !shift => self.code.change_case(true),
            gdk::Key::l if !shift => self.code.change_case(false),
            gdk::Key::slash => self.toggle_comment(),
            gdk::Key::o if !shift => self.open_file(),
            gdk::Key::s if !shift => self.save_file(),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    /// Ask for a line number and jump to it.
    fn ask_line(self: &Rc<Self>) {
        let buffer = &self.code.buffer;
        let current = buffer.iter_at_mark(&buffer.get_insert()).line() + 1;
        let last = buffer.line_count();
        let entry = gtk::Entry::builder()
            .text(current.to_string())
            .input_purpose(gtk::InputPurpose::Digits)
            .activates_default(true)
            .build();
        let dialog = adw::AlertDialog::new(
            Some("Go to Line"),
            Some(&format!("Line 1 to {last}")),
        );
        dialog.set_extra_child(Some(&entry));
        dialog.add_responses(&[("cancel", "Cancel"), ("go", "Go")]);
        dialog.set_close_response("cancel");
        dialog.set_default_response(Some("go"));
        dialog.set_response_appearance("go", adw::ResponseAppearance::Suggested);
        let t = self.clone();
        dialog.connect_response(None, move |_, response| {
            if response == "go"
                && let Ok(line) = entry.text().trim().parse::<i32>()
            {
                t.code.go_to_line(line);
            } else {
                t.code.view.grab_focus();
            }
        });
        dialog.present(self.ctx.window().as_ref());
    }

    fn shortcut_groups(&self) -> ShortcutGroups {
        let syntax = self.ctx.driver.syntax();
        shortcut_groups(
            beautify::can_beautify(syntax),
            beautify::comment_prefix(syntax).is_some(),
        )
    }

    /// The shortcut popover, or a dialog when its button is in the overflow menu.
    fn show_shortcuts(&self) {
        if self.shortcuts.is_mapped() {
            self.shortcuts.popup();
            return;
        }
        let list = shortcuts_list(&self.shortcut_groups());
        list.set_orientation(gtk::Orientation::Vertical);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .propagate_natural_height(true)
                .build(),
        ));
        let dialog = adw::Dialog::builder()
            .title("Keyboard Shortcuts")
            .child(&view)
            .content_width(460)
            .content_height(640)
            .build();
        dialog.present(self.ctx.window().as_ref());
    }

    /// `query.*` actions, used by the overflow menu.
    fn add_actions(self: &Rc<Self>) {
        let group = gio::SimpleActionGroup::new();
        let add = |name: &str, f: fn(&Rc<Self>)| {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(t) = weak.upgrade() {
                    f(&t);
                }
            });
            group.add_action(&action);
            action
        };
        add("beautify", |t| t.beautify());
        add("comment", |t| t.toggle_comment());
        add("explain", |t| t.explain());
        add("find", |t| t.find.show(false));
        add("replace", |t| t.find.show(true));
        add("go-to-line", |t| t.ask_line());
        add("open", |t| t.open_file());
        add("save", |t| t.save_file());
        add("clear", |t| {
            t.code.buffer.set_text("");
            t.code.view.grab_focus();
        });
        add("shortcuts", |t| t.show_shortcuts());
        let undo = add("undo", |t| t.code.undo());
        let redo = add("redo", |t| t.code.redo());
        let buffer = &self.code.buffer;
        buffer.bind_property("can-undo", &undo, "enabled").sync_create().build();
        buffer.bind_property("can-redo", &redo, "enabled").sync_create().build();

        let snippet = gio::SimpleAction::new("snippet", Some(glib::VariantTy::UINT32));
        let weak = Rc::downgrade(self);
        snippet.connect_activate(move |_, arg| {
            if let (Some(t), Some(i)) = (weak.upgrade(), arg.and_then(|a| a.get::<u32>())) {
                let snippets = t.ctx.driver.snippets();
                if let Some((_, text)) = snippets.get(i as usize) {
                    t.insert_snippet(text);
                }
            }
        });
        group.add_action(&snippet);
        self.widget.insert_action_group("query", Some(&group));
    }

    /// The overflow menu: the text tools, plus the icon tools when `narrow`.
    fn overflow_menu(&self, narrow: bool) -> gio::Menu {
        let syntax = self.ctx.driver.syntax();
        let menu = gio::Menu::new();
        let tools = gio::Menu::new();
        let snippets = self.ctx.driver.snippets();
        if !snippets.is_empty() {
            let list = gio::Menu::new();
            for (i, (label, _)) in snippets.iter().enumerate() {
                let item = gio::MenuItem::new(Some(&label.replace('_', "__")), None);
                item.set_action_and_target_value(Some("query.snippet"), Some(&(i as u32).to_variant()));
                list.append_item(&item);
            }
            tools.append_submenu(Some("Snippets"), &list);
        }
        if beautify::can_beautify(syntax) {
            tools.append(Some("Beautify"), Some("query.beautify"));
        }
        if beautify::comment_prefix(syntax).is_some() {
            tools.append(Some("Comment"), Some("query.comment"));
        }
        if self.ctx.driver.can_explain() {
            tools.append(Some("Explain"), Some("query.explain"));
        }
        if tools.n_items() > 0 {
            menu.append_section(None, &tools);
        }
        if narrow {
            let edit = gio::Menu::new();
            edit.append(Some("Undo"), Some("query.undo"));
            edit.append(Some("Redo"), Some("query.redo"));
            edit.append(Some("Find"), Some("query.find"));
            edit.append(Some("Find and Replace"), Some("query.replace"));
            edit.append(Some("Go to Line…"), Some("query.go-to-line"));
            menu.append_section(None, &edit);
            let file = gio::Menu::new();
            file.append(Some("Open…"), Some("query.open"));
            file.append(Some("Save…"), Some("query.save"));
            file.append(Some("Clear"), Some("query.clear"));
            menu.append_section(None, &file);
            let help = gio::Menu::new();
            help.append(Some("Keyboard Shortcuts"), Some("query.shortcuts"));
            menu.append_section(None, &help);
        }
        menu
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

    /// Debug helper: use a toolbar tool (`DBDECK_TOOL`).
    #[cfg(debug_assertions)]
    pub fn debug_tool(self: &Rc<Self>, tool: &str) {
        match tool {
            "beautify" => self.beautify(),
            "comment" => self.toggle_comment(),
            "explain" => self.explain(),
            "snippets" => self.snippets.popup(),
            "find" => self.find.show(false),
            "replace" => self.find.show(true),
            "shortcuts" => self.show_shortcuts(),
            "more" => self.overflow.popup(),
            "goto" => self.ask_line(),
            other => eprintln!("dbdeck: unknown DBDECK_TOOL {other}"),
        }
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

    /// The selected text, or the whole editor when nothing is selected.
    fn selected_text(&self) -> String {
        match self.code.buffer.selection_bounds() {
            Some((a, b)) => self.code.buffer.text(&a, &b, false).to_string(),
            None => self.text(),
        }
    }

    /// Run the selection if there is one, else the whole editor.
    pub fn run(self: &Rc<Self>) {
        self.start(false);
    }

    /// Show the query plan of the selection or the whole editor.
    pub fn explain(self: &Rc<Self>) {
        self.start(true);
    }

    fn start(self: &Rc<Self>, explain: bool) {
        if self.running.get() {
            return;
        }
        let text = self.selected_text();
        if text.trim().is_empty() {
            return;
        }
        self.running.set(true);
        self.run_button.set_sensitive(false);
        self.spinner.start();
        self.status
            .set_text(if explain { "Explaining…" } else { "Running…" });
        let changes_schema = !explain && changes_schema(self.ctx.driver.syntax(), &text);
        let driver = self.ctx.driver.clone();
        let db = self.current_db();
        let this = self.clone();
        runtime::spawn(
            async move {
                let start = Instant::now();
                let r = if explain {
                    driver.explain(db.as_deref(), &text).await
                } else {
                    driver.execute(db.as_deref(), &text).await
                };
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

    /// Replace the selection (or everything) with `f(text)`, as one undo step.
    fn transform(&self, f: impl FnOnce(&str) -> anyhow::Result<String>) {
        let buffer = &self.code.buffer;
        let (mut start, mut end) = buffer
            .selection_bounds()
            .unwrap_or_else(|| buffer.bounds());
        let had_selection = buffer.has_selection();
        let text = buffer.text(&start, &end, false).to_string();
        if text.trim().is_empty() {
            return;
        }
        match f(&text) {
            Ok(new) if new != text => {
                let offset = start.offset();
                buffer.begin_user_action();
                buffer.delete(&mut start, &mut end);
                buffer.insert(&mut start, &new);
                buffer.end_user_action();
                if had_selection {
                    let a = buffer.iter_at_offset(offset);
                    let b = buffer.iter_at_offset(offset + new.chars().count() as i32);
                    buffer.select_range(&a, &b);
                }
            }
            Ok(_) => {}
            Err(e) => self.ctx.toast(format!("{e:#}")),
        }
    }

    fn beautify(&self) {
        let syntax = self.ctx.driver.syntax();
        if beautify::can_beautify(syntax) {
            self.transform(|t| beautify::beautify(syntax, t));
        }
    }

    /// Comment or uncomment the lines the selection touches (or the cursor's line).
    fn toggle_comment(&self) {
        let Some(prefix) = beautify::comment_prefix(self.ctx.driver.syntax()) else {
            return;
        };
        let (a, b) = self.code.line_span();
        self.code.buffer.select_range(&a, &b);
        self.transform(|t| Ok(beautify::toggle_comment(t, prefix)));
    }

    /// Insert a snippet after the current text and select it, so Run runs just it.
    fn insert_snippet(&self, text: &str) {
        let buffer = &self.code.buffer;
        let mut end = buffer.end_iter();
        let existing = buffer.text(&buffer.start_iter(), &end, false);
        let sep = match existing.as_str() {
            "" => "",
            t if t.ends_with("\n\n") => "",
            t if t.ends_with('\n') => "\n",
            _ => "\n\n",
        };
        buffer.begin_user_action();
        buffer.insert(&mut end, sep);
        let start = end.offset();
        buffer.insert(&mut end, text);
        buffer.end_user_action();
        let a = buffer.iter_at_offset(start);
        buffer.select_range(&a, &buffer.end_iter());
        self.code.view.scroll_to_iter(&mut buffer.end_iter(), 0.0, false, 0.0, 0.0);
        self.code.view.grab_focus();
    }

    fn file_extension(&self) -> &'static str {
        match self.ctx.driver.syntax() {
            Syntax::Mongo => "json",
            s if s.is_sql() => "sql",
            _ => "txt",
        }
    }

    fn open_file(self: &Rc<Self>) {
        let picker = gtk::FileDialog::builder()
            .title("Open Query")
            .modal(true)
            .build();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Query files"));
        filter.add_suffix(self.file_extension());
        filter.add_suffix("txt");
        let all = gtk::FileFilter::new();
        all.set_name(Some("All files"));
        all.add_pattern("*");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        filters.append(&all);
        picker.set_filters(Some(&filters));
        let (t, window) = (self.clone(), self.ctx.window());
        glib::spawn_future_local(async move {
            let Ok(Some(path)) = picker.open_future(window.as_ref()).await.map(|f| f.path())
            else {
                return;
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    t.code.buffer.begin_user_action();
                    t.code.buffer.set_text(&text);
                    t.code.buffer.end_user_action();
                    t.code.buffer.place_cursor(&t.code.buffer.start_iter());
                    t.ctx.toast(format!("Opened {}", path.display()));
                }
                Err(e) => t.ctx.error(&anyhow::Error::from(e).context(format!("reading {}", path.display()))),
            }
        });
    }

    fn save_file(self: &Rc<Self>) {
        let text = self.text();
        if text.trim().is_empty() {
            self.ctx.toast("The editor is empty");
            return;
        }
        let name = format!("{}-query.{}", self.ctx.conn.id, self.file_extension());
        let t = self.clone();
        glib::spawn_future_local(async move {
            if let Some(path) = super::actions::ask_save_path(&t.ctx, &name).await {
                match std::fs::write(&path, text) {
                    Ok(()) => t.ctx.toast(format!("Saved: {}", path.display())),
                    Err(e) => t.ctx.error(&e.into()),
                }
            }
        });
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
            match crate::fsutil::write_private(&path, tsv) {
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

/// The Query editor's shortcuts, by group: (keys, what they do). Keys are
/// joined by `+`; alternatives are separated by ` / `.
fn shortcut_groups(beautify: bool, comment: bool) -> ShortcutGroups {
    let mut query = vec![
        ("Ctrl+Enter / F5", "Run the selection or the whole query"),
        ("Ctrl+Space", "Show suggestions"),
    ];
    if beautify {
        query.push(("Ctrl+Shift+F", "Beautify"));
    }
    if comment {
        query.push(("Ctrl+/", "Comment or uncomment lines"));
    }
    query.extend([
        ("Ctrl+O", "Open a query file"),
        ("Ctrl+S", "Save the query to a file"),
    ]);
    vec![
        ("Query", query),
        (
            "Edit",
            vec![
                ("Ctrl+Z", "Undo"),
                ("Ctrl+Shift+Z / Ctrl+Y", "Redo"),
                ("Ctrl+X", "Cut"),
                ("Ctrl+C", "Copy"),
                ("Ctrl+V", "Paste"),
                ("Ctrl+A", "Select all"),
                ("Ctrl+D", "Duplicate line or selection"),
                ("Ctrl+Shift+K", "Delete line"),
                ("Alt+↑ / Alt+↓", "Move line up / down"),
                ("Tab / Shift+Tab", "Indent / unindent"),
                ("Ctrl+U", "Upper case"),
                ("Ctrl+L", "Lower case"),
            ],
        ),
        (
            "Find",
            vec![
                ("Ctrl+F", "Find"),
                ("Ctrl+H", "Find and replace"),
                ("Enter / F3", "Next match"),
                ("Shift+Enter / Shift+F3", "Previous match"),
                ("Ctrl+Enter", "Replace all (in the replace box)"),
                ("Escape", "Close the find bar"),
                ("Ctrl+G", "Go to line"),
            ],
        ),
        ("General", vec![("Ctrl+?", "Show keyboard shortcuts")]),
    ]
}

/// `groups` with each key drawn as a keycap, in two columns (Edit and General
/// on the right); set the box vertical for one column.
fn shortcuts_list(groups: &[ShortcutGroup]) -> gtk::Box {
    let columns = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(36)
        .build();
    columns.add_css_class("shortcuts-list");
    let new_column = || {
        gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .width_request(280)
            .build()
    };
    let (left, right) = (new_column(), new_column());
    for (title, rows) in groups {
        let column = if matches!(*title, "Edit" | "General") { &right } else { &left };
        let heading = gtk::Label::builder().label(*title).xalign(0.0).build();
        heading.add_css_class("heading");
        if column.first_child().is_some() {
            heading.set_margin_top(10);
        }
        column.append(&heading);
        for (keys, what) in rows {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.append(
                &gtk::Label::builder()
                    .label(*what)
                    .xalign(0.0)
                    .wrap(true)
                    .hexpand(true)
                    .build(),
            );
            let caps = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(3)
                .valign(gtk::Align::Center)
                .build();
            for (n, alternative) in keys.split(" / ").enumerate() {
                if n > 0 {
                    caps.append(&dim_label("/"));
                }
                for key in alternative.split('+').filter(|k| !k.is_empty()) {
                    let cap = gtk::Label::new(Some(key));
                    cap.add_css_class("keycap");
                    caps.append(&cap);
                }
            }
            row.append(&caps);
            column.append(&row);
        }
    }
    columns.append(&left);
    columns.append(&right);
    columns
}
