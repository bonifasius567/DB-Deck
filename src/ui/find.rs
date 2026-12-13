//! Find / replace bar for the query editor, built on GtkSourceView's search.

use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib};
use sourceview5::prelude::*;

use super::icon_button;

pub struct FindBar {
    pub widget: gtk::Revealer,
    view: sourceview5::View,
    buffer: sourceview5::Buffer,
    context: sourceview5::SearchContext,
    entry: gtk::SearchEntry,
    replace_entry: gtk::Entry,
    replace_row: gtk::Box,
    count: gtk::Label,
    find_row: gtk::Box,
    options: gtk::Box,
    options_menu: gtk::MenuButton,
}

impl FindBar {
    pub fn new(view: &sourceview5::View, buffer: &sourceview5::Buffer) -> Rc<Self> {
        let settings = sourceview5::SearchSettings::builder()
            .wrap_around(true)
            .build();
        let context = sourceview5::SearchContext::new(buffer, Some(&settings));
        context.set_highlight(false);

        // ── find row ────────────────────────────────────────────
        let entry = gtk::SearchEntry::builder()
            .placeholder_text("Find")
            .width_chars(28)
            .build();
        let prev = icon_button("go-up-symbolic", "Previous match (Shift+Enter / Shift+F3)");
        let next = icon_button("go-down-symbolic", "Next match (Enter / F3)");
        let count = gtk::Label::builder().width_chars(10).xalign(0.0).build();
        count.add_css_class("dim-label");
        count.add_css_class("numeric");
        let case = option_toggle("Aa", "Match case");
        let word = option_toggle("W", "Whole words only");
        let regex = option_toggle(".*", "Regular expression");
        settings
            .bind_property("case-sensitive", &case, "active")
            .bidirectional()
            .sync_create()
            .build();
        settings
            .bind_property("at-word-boundaries", &word, "active")
            .bidirectional()
            .sync_create()
            .build();
        settings
            .bind_property("regex-enabled", &regex, "active")
            .bidirectional()
            .sync_create()
            .build();
        let toggle_replace = gtk::ToggleButton::builder()
            .icon_name("edit-find-replace-symbolic")
            .tooltip_text("Show replace (Ctrl+H)")
            .build();
        toggle_replace.add_css_class("flat");
        let close = icon_button("window-close-symbolic", "Close (Escape)");

        // The same options as check boxes, for narrow pages.
        let options_list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        for (property, label) in [
            ("case-sensitive", "Match case"),
            ("at-word-boundaries", "Whole words only"),
            ("regex-enabled", "Regular expression"),
        ] {
            let check = gtk::CheckButton::with_label(label);
            settings
                .bind_property(property, &check, "active")
                .bidirectional()
                .sync_create()
                .build();
            options_list.append(&check);
        }
        let options_menu = gtk::MenuButton::builder()
            .icon_name("emblem-system-symbolic")
            .tooltip_text("Search options")
            .popover(&gtk::Popover::builder().child(&options_list).build())
            .visible(false)
            .build();
        options_menu.add_css_class("flat");

        // Entry, then the buttons: side by side, or stacked on narrow pages.
        let find_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        find_row.append(&entry);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        buttons.set_hexpand(true);
        buttons.append(&prev);
        buttons.append(&next);
        buttons.append(&count);
        let options = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        options.add_css_class("linked");
        options.append(&case);
        options.append(&word);
        options.append(&regex);
        buttons.append(&options);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        buttons.append(&spacer);
        buttons.append(&options_menu);
        buttons.append(&toggle_replace);
        buttons.append(&close);
        find_row.append(&buttons);

        // ── replace row ─────────────────────────────────────────
        let replace_entry = gtk::Entry::builder()
            .placeholder_text("Replace with")
            .width_chars(28)
            .build();
        let replace = gtk::Button::with_label("Replace");
        replace.set_tooltip_text(Some("Replace this match and go to the next (Enter)"));
        let replace_all = gtk::Button::with_label("Replace All");
        replace_all.set_tooltip_text(Some("Replace every match (Ctrl+Enter)"));
        let replace_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        replace_row.append(&replace_entry);
        replace_row.append(&replace);
        replace_row.append(&replace_all);
        replace_row.set_visible(false);
        toggle_replace
            .bind_property("active", &replace_row, "visible")
            .bidirectional()
            .sync_create()
            .build();

        let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
        content.add_css_class("toolbar-row");
        content.add_css_class("find-bar");
        content.append(&find_row);
        content.append(&replace_row);
        let widget = gtk::Revealer::builder()
            .child(&content)
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .build();

        let this = Rc::new(Self {
            widget,
            view: view.clone(),
            buffer: buffer.clone(),
            context,
            entry,
            replace_entry,
            replace_row,
            count,
            find_row,
            options,
            options_menu,
        });

        // ── wiring ──────────────────────────────────────────────
        let t = this.clone();
        this.entry.connect_search_changed(move |e| {
            let text = e.text();
            t.context
                .settings()
                .set_search_text((!text.is_empty()).then_some(text.as_str()));
            // Search as you type, from where the current selection starts.
            let from = t.buffer.selection_bounds().map_or_else(
                || t.buffer.iter_at_mark(&t.buffer.get_insert()),
                |(a, _)| a,
            );
            if !text.is_empty() {
                t.find_from(&from, true);
            }
            t.update_count();
        });
        let t = this.clone();
        this.entry.connect_activate(move |_| t.next());
        let t = this.clone();
        this.entry.connect_next_match(move |_| t.next());
        let t = this.clone();
        this.entry.connect_previous_match(move |_| t.previous());
        let t = this.clone();
        this.entry.connect_stop_search(move |_| t.hide());
        let t = this.clone();
        prev.connect_clicked(move |_| t.previous());
        let t = this.clone();
        next.connect_clicked(move |_| t.next());
        let t = this.clone();
        close.connect_clicked(move |_| t.hide());
        let t = this.clone();
        this.replace_entry.connect_activate(move |_| t.replace_one());
        let t = this.clone();
        replace.connect_clicked(move |_| t.replace_one());
        let t = this.clone();
        replace_all.connect_clicked(move |_| t.replace_all());
        let t = this.clone();
        this.context
            .connect_occurrences_count_notify(move |_| t.update_count());
        let t = this.clone();
        this.context.connect_regex_error_notify(move |_| t.update_count());
        let t = this.clone();
        this.buffer.connect_mark_set(move |_, _, mark| {
            if mark.name().as_deref() == Some("insert") && t.is_open() {
                t.update_count();
            }
        });

        // Keys shared by both entries: Shift+Enter, F3, Escape, Ctrl+Enter.
        for widget in [
            this.entry.upcast_ref::<gtk::Widget>(),
            this.replace_entry.upcast_ref(),
        ] {
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let t = this.clone();
            keys.connect_key_pressed(move |_, key, _, mods| {
                let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
                let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
                let enter = matches!(key, gdk::Key::Return | gdk::Key::KP_Enter);
                match key {
                    _ if enter && ctrl => t.replace_all(),
                    _ if enter && shift => t.previous(),
                    gdk::Key::F3 if shift => t.previous(),
                    gdk::Key::F3 => t.next(),
                    gdk::Key::Escape => t.hide(),
                    gdk::Key::h | gdk::Key::H if ctrl => t.show(true),
                    gdk::Key::f | gdk::Key::F if ctrl && !shift => t.show(false),
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            });
            widget.add_controller(keys);
        }
        this
    }

    /// Narrow layout: the entries take the full width, with the buttons
    /// below the search box and the options in a menu.
    pub fn add_narrow_setters(&self, bp: &adw::Breakpoint) {
        bp.add_setter(&self.find_row, "orientation", Some(&gtk::Orientation::Vertical.to_value()));
        for entry in [self.entry.upcast_ref::<gtk::Widget>(), self.replace_entry.upcast_ref()] {
            bp.add_setter(entry, "hexpand", Some(&true.to_value()));
            bp.add_setter(entry, "width-chars", Some(&6.to_value()));
        }
        bp.add_setter(&self.options, "visible", Some(&false.to_value()));
        bp.add_setter(&self.options_menu, "visible", Some(&true.to_value()));
    }

    pub fn is_open(&self) -> bool {
        self.widget.reveals_child()
    }

    /// Open the bar (with the replace row when `replace`), seeded with the
    /// selected text when it fits on one line.
    pub fn show(&self, replace: bool) {
        if let Some((a, b)) = self.buffer.selection_bounds() {
            let selected = self.buffer.text(&a, &b, false);
            if !selected.contains('\n') {
                let text = if self.context.settings().is_regex_enabled() {
                    glib::Regex::escape_string(&selected).to_string()
                } else {
                    selected.to_string()
                };
                self.entry.set_text(&text);
            }
        }
        if replace {
            self.replace_row.set_visible(true);
        }
        self.widget.set_reveal_child(true);
        self.context.set_highlight(true);
        if replace && !self.entry.text().is_empty() {
            self.replace_entry.grab_focus();
        } else {
            self.entry.grab_focus();
            self.entry.select_region(0, -1);
        }
        self.update_count();
    }

    pub fn hide(&self) {
        self.widget.set_reveal_child(false);
        self.context.set_highlight(false);
        self.view.grab_focus();
    }

    /// Select the next match after the selection (or cursor).
    pub fn next(&self) {
        let from = self.buffer.selection_bounds().map_or_else(
            || self.buffer.iter_at_mark(&self.buffer.get_insert()),
            |(_, b)| b,
        );
        self.find_from(&from, true);
    }

    /// Select the match before the selection (or cursor).
    pub fn previous(&self) {
        let from = self.buffer.selection_bounds().map_or_else(
            || self.buffer.iter_at_mark(&self.buffer.get_insert()),
            |(a, _)| a,
        );
        self.find_from(&from, false);
    }

    fn find_from(&self, from: &gtk::TextIter, forward: bool) -> bool {
        if self.context.settings().search_text().is_none() {
            return false;
        }
        let found = if forward {
            self.context.forward(from)
        } else {
            self.context.backward(from)
        };
        match found {
            Some((a, b, _wrapped)) => {
                self.buffer.select_range(&a, &b);
                self.view
                    .scroll_to_mark(&self.buffer.get_insert(), 0.1, false, 0.0, 0.0);
                true
            }
            None => false,
        }
    }

    /// Replace the selected match, then go to the next one.
    fn replace_one(&self) {
        let replacement = self.replace_entry.text();
        if let Some((mut a, mut b)) = self.buffer.selection_bounds()
            && self.context.occurrence_position(&a, &b) > 0
        {
            if let Err(e) = self.context.replace(&mut a, &mut b, &replacement) {
                self.show_error(&e.to_string());
                return;
            }
            self.buffer.place_cursor(&b);
        }
        self.next();
    }

    fn replace_all(&self) {
        if self.context.settings().search_text().is_none() {
            return;
        }
        match self.context.replace_all(&self.replace_entry.text()) {
            Ok(n) => {
                self.count.remove_css_class("error-text");
                self.count.set_text(&match n {
                    1 => "1 replaced".to_string(),
                    n => format!("{n} replaced"),
                });
            }
            Err(e) => self.show_error(&e.to_string()),
        }
    }

    fn show_error(&self, msg: &str) {
        self.count.add_css_class("error-text");
        self.count.set_text("Invalid");
        self.count.set_tooltip_text(Some(msg));
    }

    /// "3 of 12", "No results" or the regex error.
    fn update_count(&self) {
        if let Some(e) = self.context.regex_error() {
            self.show_error(e.message());
            return;
        }
        self.count.remove_css_class("error-text");
        self.count.set_tooltip_text(None);
        if self.entry.text().is_empty() {
            self.count.set_text("");
            return;
        }
        let total = self.context.occurrences_count();
        let position = self
            .buffer
            .selection_bounds()
            .map_or(0, |(a, b)| self.context.occurrence_position(&a, &b));
        self.count.set_text(&match (total, position) {
            (n, _) if n < 0 => String::new(), // still counting
            (0, _) => "No results".to_string(),
            (n, p) if p > 0 => format!("{p} of {n}"),
            (1, _) => "1 match".to_string(),
            (n, _) => format!("{n} matches"),
        });
    }
}

fn option_toggle(label: &str, tooltip: &str) -> gtk::ToggleButton {
    let b = gtk::ToggleButton::builder()
        .label(label)
        .tooltip_text(tooltip)
        .build();
    b.add_css_class("find-option");
    b
}
