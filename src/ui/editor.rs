//! Query editor: a GtkSourceView with syntax highlighting that follows the
//! light/dark style, and a completion provider fed by [`crate::completion`].

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Once;

use adw::prelude::*;
use glib::subclass::prelude::*;
use gtk::{gio, glib};
use sourceview5::prelude::*;
use sourceview5::subclass::prelude::*;

use crate::completion::{self, Candidate, Syntax};

/// Words the provider can suggest; shared between the Query page and the provider.
pub struct Vocabulary {
    syntax: Syntax,
    cands: RefCell<Vec<Candidate>>,
}

pub struct Editor {
    pub view: sourceview5::View,
    pub buffer: sourceview5::Buffer,
    vocab: Rc<Vocabulary>,
}

impl Editor {
    pub fn new(syntax: Syntax) -> Self {
        register_languages();
        let buffer = sourceview5::Buffer::new(None);
        buffer.set_highlight_matching_brackets(true);
        if let Some(lang) = syntax
            .language_id()
            .and_then(|id| sourceview5::LanguageManager::default().language(id))
        {
            buffer.set_language(Some(&lang));
        }
        follow_style(&buffer);

        let view = sourceview5::View::builder()
            .buffer(&buffer)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .show_line_numbers(true)
            .highlight_current_line(true)
            .auto_indent(true)
            .indent_on_tab(true)
            .insert_spaces_instead_of_tabs(true)
            .tab_width(4)
            .indent_width(4)
            .smart_backspace(true)
            .top_margin(8)
            .bottom_margin(8)
            .left_margin(6)
            .right_margin(12)
            .build();
        view.add_css_class("query-editor");

        let vocab = Rc::new(Vocabulary {
            syntax,
            cands: RefCell::new(completion::keywords(syntax)),
        });
        let completion = view.completion();
        completion.set_select_on_show(true);
        completion.set_show_icons(true);
        completion.set_page_size(10);
        if syntax != Syntax::Plain {
            completion.add_provider(&Provider::new(vocab.clone()));
        }
        Self {
            view,
            buffer,
            vocab,
        }
    }

    /// Replace the schema objects (the keyword list stays).
    pub fn set_objects(&self, objects: Vec<Candidate>) {
        let mut all = completion::keywords(self.vocab.syntax);
        all.extend(objects);
        *self.vocab.cands.borrow_mut() = all;
    }

    pub fn undo(&self) {
        if self.buffer.can_undo() {
            self.buffer.undo();
            self.scroll_to_cursor();
        }
    }

    pub fn redo(&self) {
        if self.buffer.can_redo() {
            self.buffer.redo();
            self.scroll_to_cursor();
        }
    }

    fn scroll_to_cursor(&self) {
        self.view
            .scroll_to_mark(&self.buffer.get_insert(), 0.1, false, 0.0, 0.0);
    }

    /// Start of the first and end of the last line the selection (or cursor) touches.
    pub fn line_span(&self) -> (gtk::TextIter, gtk::TextIter) {
        let buffer = &self.buffer;
        let (mut a, mut b) = buffer.selection_bounds().unwrap_or_else(|| {
            let i = buffer.iter_at_mark(&buffer.get_insert());
            (i, i)
        });
        // A selection ending at the start of a line does not include that line.
        if b.starts_line() && b.offset() > a.offset() {
            b.backward_char();
        }
        a.set_line_offset(0);
        if !b.ends_line() {
            b.forward_to_line_end();
        }
        (a, b)
    }

    /// Duplicate the selection, or the current line(s) when nothing is selected.
    pub fn duplicate(&self) {
        let buffer = &self.buffer;
        buffer.begin_user_action();
        if let Some((a, mut b)) = buffer.selection_bounds() {
            let text = buffer.text(&a, &b, false);
            let start = b.offset();
            buffer.insert(&mut b, &text);
            let a = buffer.iter_at_offset(start);
            buffer.select_range(&a, &b);
        } else {
            // Keep the cursor at the same spot, now in the copy below.
            let cursor = buffer.iter_at_mark(&buffer.get_insert()).offset();
            let (a, mut b) = self.line_span();
            let text = buffer.text(&a, &b, false);
            buffer.insert(&mut b, &format!("\n{text}"));
            let moved = cursor + text.chars().count() as i32 + 1;
            buffer.place_cursor(&buffer.iter_at_offset(moved));
        }
        buffer.end_user_action();
        self.scroll_to_cursor();
    }

    /// Delete the line(s) the selection or cursor is on.
    pub fn delete_lines(&self) {
        let buffer = &self.buffer;
        let (mut a, mut b) = self.line_span();
        // Take the line break too: the one after, or before on the last line.
        if !b.forward_char() && a.backward_char() {
            a.forward_to_line_end();
        }
        buffer.begin_user_action();
        buffer.delete(&mut a, &mut b);
        buffer.end_user_action();
    }

    /// Move the line(s) the selection or cursor is on one line up or down.
    pub fn move_lines(&self, down: bool) {
        self.view.emit_move_lines(down);
        self.scroll_to_cursor();
    }

    /// Change the selection (or the word at the cursor) to upper or lower case.
    pub fn change_case(&self, upper: bool) {
        let buffer = &self.buffer;
        if !buffer.has_selection() {
            let mut a = buffer.iter_at_mark(&buffer.get_insert());
            let mut b = a;
            if !a.starts_word() {
                a.backward_word_start();
            }
            if !b.ends_word() {
                b.forward_word_end();
            }
            if a.offset() >= b.offset() {
                return;
            }
            buffer.select_range(&a, &b);
        }
        self.view.emit_change_case(if upper {
            sourceview5::ChangeCaseType::Upper
        } else {
            sourceview5::ChangeCaseType::Lower
        });
    }

    /// Put the cursor at the start of 1-based `line`.
    pub fn go_to_line(&self, line: i32) {
        let last = self.buffer.line_count();
        if let Some(iter) = self.buffer.iter_at_line((line.clamp(1, last.max(1))) - 1) {
            self.buffer.place_cursor(&iter);
            self.view.scroll_to_mark(&self.buffer.get_insert(), 0.1, true, 0.0, 0.3);
        }
        self.view.grab_focus();
    }
}

/// Use the Adwaita scheme matching the app's light/dark style, now and later.
fn follow_style(buffer: &sourceview5::Buffer) {
    let manager = adw::StyleManager::default();
    let apply = |buffer: &sourceview5::Buffer, dark: bool| {
        let id = if dark { "Adwaita-dark" } else { "Adwaita" };
        if let Some(scheme) = sourceview5::StyleSchemeManager::default().scheme(id) {
            buffer.set_style_scheme(Some(&scheme));
        }
    };
    apply(buffer, manager.is_dark());
    let weak = buffer.downgrade();
    manager.connect_dark_notify(move |m| {
        if let Some(b) = weak.upgrade() {
            apply(&b, m.is_dark());
        }
    });
}

/// Language specs for the command languages GtkSourceView does not ship.
const REDIS_LANG: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<language id="dbdeck-redis" name="Redis commands" version="2.0" _section="Other">
  <metadata><property name="line-comment-start">#</property></metadata>
  <styles>
    <style id="command" name="Command" map-to="def:keyword"/>
    <style id="directive" name="Directive" map-to="def:preprocessor"/>
    <style id="option" name="Option" map-to="def:type"/>
    <style id="string" name="String" map-to="def:string"/>
    <style id="number" name="Number" map-to="def:number"/>
  </styles>
  <definitions>
    <context id="dbdeck-redis">
      <include>
        <context id="directive" style-ref="directive"><match>^\s*#\S*</match></context>
        <context id="command" style-ref="command"><match>^\s*[A-Za-z][A-Za-z0-9._]*</match></context>
        <context id="double-quoted" style-ref="string" end-at-line-end="true">
          <start>"</start><end>"</end>
          <include><context ref="def:escape"/></include>
        </context>
        <context id="single-quoted" style-ref="string" end-at-line-end="true">
          <start>'</start><end>'</end>
        </context>
        <context id="option" style-ref="option">
          <match>(?i)(?&lt;![\w:.-])(WITHSCORES|MATCH|COUNT|TYPE|LIMIT|EX|PX|NX|XX|KEEPTTL|GET|BYSCORE|BYLEX|REV)(?![\w:.-])</match>
        </context>
        <context id="number" style-ref="number">
          <match>(?&lt;![\w:.-])[+-]?[0-9]+(\.[0-9]+)?(?![\w:.-])</match>
        </context>
      </include>
    </context>
  </definitions>
</language>
"##;

const KAFKA_LANG: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<language id="dbdeck-kafka" name="Kafka commands" version="2.0" _section="Other">
  <styles>
    <style id="command" name="Command" map-to="def:keyword"/>
    <style id="string" name="String" map-to="def:string"/>
    <style id="number" name="Number" map-to="def:number"/>
  </styles>
  <definitions>
    <context id="dbdeck-kafka">
      <include>
        <context id="command" style-ref="command">
          <match>^\s*(topics|list|describe|consume|produce|create-topic|delete-topic)(?!\S)</match>
        </context>
        <context id="double-quoted" style-ref="string" end-at-line-end="true">
          <start>"</start><end>"</end>
          <include><context ref="def:escape"/></include>
        </context>
        <context id="single-quoted" style-ref="string" end-at-line-end="true">
          <start>'</start><end>'</end>
        </context>
        <context id="number" style-ref="number">
          <match>(?&lt;!\S)[0-9]+(?!\S)</match>
        </context>
      </include>
    </context>
  </definitions>
</language>
"##;

/// T-SQL: the bundled SQL language plus SQL Server words, `[names]` and `@variables`.
const TSQL_LANG: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<language id="dbdeck-tsql" name="T-SQL" version="2.0" _section="Source">
  <metadata>
    <property name="line-comment-start">--</property>
    <property name="block-comment-start">/*</property>
    <property name="block-comment-end">*/</property>
  </metadata>
  <styles>
    <style id="keyword" name="Keyword" map-to="def:keyword"/>
    <style id="type" name="Data Type" map-to="def:type"/>
    <style id="function" name="Function" map-to="def:function"/>
    <style id="batch" name="Batch separator" map-to="def:preprocessor"/>
    <style id="variable" name="Variable" map-to="def:identifier"/>
    <style id="bracketed" name="Bracketed name" map-to="def:special-char"/>
  </styles>
  <default-regex-options case-sensitive="false"/>
  <definitions>
    <context id="dbdeck-tsql">
      <include>
        <context id="batch" style-ref="batch"><match>^\s*GO(\s+[0-9]+)?\s*$</match></context>
        <context id="bracketed" style-ref="bracketed"><match>\[[^\]\n]*\]</match></context>
        <context id="variable" style-ref="variable"><match>@@?[A-Za-z_][A-Za-z0-9_@$#]*</match></context>
        <context id="keyword" style-ref="keyword">
          <keyword>TOP</keyword><keyword>NOLOCK</keyword><keyword>DECLARE</keyword><keyword>PRINT</keyword>
          <keyword>IDENTITY</keyword><keyword>OUTPUT</keyword><keyword>APPLY</keyword><keyword>TRY</keyword>
          <keyword>CATCH</keyword><keyword>THROW</keyword><keyword>RAISERROR</keyword><keyword>NOCOUNT</keyword>
          <keyword>MERGE</keyword><keyword>USE</keyword><keyword>EXEC</keyword><keyword>EXECUTE</keyword>
          <keyword>PROC</keyword><keyword>OFFSET</keyword><keyword>FETCH</keyword><keyword>ONLY</keyword>
        </context>
        <context id="type" style-ref="type">
          <keyword>NVARCHAR</keyword><keyword>NCHAR</keyword><keyword>NTEXT</keyword><keyword>TINYINT</keyword>
          <keyword>BIT</keyword><keyword>DATETIME2</keyword><keyword>DATETIMEOFFSET</keyword>
          <keyword>SMALLDATETIME</keyword><keyword>UNIQUEIDENTIFIER</keyword><keyword>VARBINARY</keyword>
          <keyword>MONEY</keyword><keyword>SYSNAME</keyword><keyword>MAX</keyword>
        </context>
        <context id="function" style-ref="function">
          <keyword>GETDATE</keyword><keyword>GETUTCDATE</keyword><keyword>SYSDATETIME</keyword>
          <keyword>ISNULL</keyword><keyword>NEWID</keyword><keyword>TRY_CAST</keyword><keyword>TRY_CONVERT</keyword>
          <keyword>CONVERT</keyword><keyword>LEN</keyword><keyword>DATEADD</keyword><keyword>DATEDIFF</keyword>
          <keyword>DATEPART</keyword><keyword>STRING_AGG</keyword><keyword>OBJECT_ID</keyword>
          <keyword>OBJECT_NAME</keyword><keyword>DB_NAME</keyword><keyword>SCHEMA_NAME</keyword>
          <keyword>SCOPE_IDENTITY</keyword>
        </context>
        <context ref="sql:sql"/>
      </include>
    </context>
  </definitions>
</language>
"##;

/// Write the custom language specs to the cache folder and put that folder
/// first on the search path. Must run before any language is loaded.
fn register_languages() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("dbdeck")
            .join("language-specs");
        let written = std::fs::create_dir_all(&dir).is_ok()
            && std::fs::write(dir.join("dbdeck-redis.lang"), REDIS_LANG).is_ok()
            && std::fs::write(dir.join("dbdeck-kafka.lang"), KAFKA_LANG).is_ok()
            && std::fs::write(dir.join("dbdeck-tsql.lang"), TSQL_LANG).is_ok();
        if !written {
            eprintln!(
                "dbdeck: could not write language specs to {}",
                dir.display()
            );
            return;
        }
        let manager = sourceview5::LanguageManager::default();
        let mut paths: Vec<String> = manager
            .search_path()
            .iter()
            .map(|p| p.to_string())
            .collect();
        paths.insert(0, dir.to_string_lossy().into_owned());
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        manager.set_search_path(&refs);
    });
}

// ───────────────────────────── completion objects ─────────────────────────────

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Proposal {
        pub cand: RefCell<Option<Candidate>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Proposal {
        const NAME: &'static str = "DbDeckProposal";
        type Type = super::Proposal;
        type Interfaces = (sourceview5::CompletionProposal,);
    }

    impl ObjectImpl for Proposal {}
    impl CompletionProposalImpl for Proposal {}

    #[derive(Default)]
    pub struct Provider {
        pub vocab: RefCell<Option<Rc<Vocabulary>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Provider {
        const NAME: &'static str = "DbDeckCompletionProvider";
        type Type = super::Provider;
        type Interfaces = (sourceview5::CompletionProvider,);
    }

    impl ObjectImpl for Provider {}

    impl Provider {
        fn syntax(&self) -> Syntax {
            self.vocab
                .borrow()
                .as_ref()
                .map_or(Syntax::Plain, |v| v.syntax)
        }

        /// Proposals for the cursor position of `context`.
        fn proposals(&self, context: &sourceview5::CompletionContext) -> gio::ListStore {
            let store = gio::ListStore::new::<super::Proposal>();
            let Some(vocab) = self.vocab.borrow().clone() else {
                return store;
            };
            let Some(buffer) = context.buffer() else {
                return store;
            };
            let cursor = buffer.iter_at_mark(&buffer.get_insert());
            let before = buffer.text(&buffer.start_iter(), &cursor, true);
            let full = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
            let explicit = context.activation() == sourceview5::CompletionActivation::UserRequested;
            let cands = vocab.cands.borrow();
            let found = completion::suggest(vocab.syntax, &cands, &before, &full, explicit);
            let items: Vec<super::Proposal> = found
                .items
                .iter()
                .map(|&i| super::Proposal::new(cands[i].clone()))
                .collect();
            store.extend_from_slice(&items);
            store
        }
    }

    impl CompletionProviderImpl for Provider {
        fn title(&self) -> Option<glib::GString> {
            Some("DB Deck".into())
        }

        fn priority(&self, _context: &sourceview5::CompletionContext) -> i32 {
            100
        }

        fn is_trigger(&self, _iter: &gtk::TextIter, c: char) -> bool {
            match self.syntax() {
                s if s.is_sql() => c == '.',
                Syntax::Mongo => c == '$',
                _ => false,
            }
        }

        fn populate_future(
            &self,
            context: &sourceview5::CompletionContext,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<gio::ListModel, glib::Error>>>>
        {
            let model = self.proposals(context).upcast::<gio::ListModel>();
            Box::pin(std::future::ready(Ok(model)))
        }

        fn populate(
            &self,
            context: &sourceview5::CompletionContext,
        ) -> Result<gio::ListModel, glib::Error> {
            Ok(self.proposals(context).upcast())
        }

        fn refilter(&self, context: &sourceview5::CompletionContext, _model: &gio::ListModel) {
            let model = self.proposals(context);
            context.set_proposals_for_provider(&*self.obj(), Some(&model));
        }

        fn display(
            &self,
            _context: &sourceview5::CompletionContext,
            proposal: &sourceview5::CompletionProposal,
            cell: &sourceview5::CompletionCell,
        ) {
            let Some(p) = proposal.downcast_ref::<super::Proposal>() else {
                return;
            };
            let cand = p.imp().cand.borrow();
            let Some(c) = cand.as_ref() else { return };
            use sourceview5::CompletionColumn as Col;
            match cell.column() {
                Col::Icon => cell.set_icon_name(c.kind.icon()),
                Col::TypedText => cell.set_text(Some(&c.word)),
                Col::After => cell.set_text(Some(&c.detail)),
                _ => cell.set_text(None),
            }
        }

        fn activate(
            &self,
            context: &sourceview5::CompletionContext,
            proposal: &sourceview5::CompletionProposal,
        ) {
            let Some(p) = proposal.downcast_ref::<super::Proposal>() else {
                return;
            };
            let Some(cand) = p.imp().cand.borrow().clone() else {
                return;
            };
            let Some(buffer) = context.buffer() else {
                return;
            };
            let syntax = self.syntax();
            let mut end = buffer.iter_at_mark(&buffer.get_insert());
            let before = buffer.text(&buffer.start_iter(), &end, true);
            let prefix = completion::typed_prefix(syntax, &before);
            let mut start = end;
            start.backward_chars(prefix.chars().count() as i32);
            let mut prev = start;
            let quote_open = prev.backward_char() && matches!(prev.char(), '"' | '[' | '\'');
            let text = completion::insert_text(syntax, &cand, prefix, quote_open);
            buffer.begin_user_action();
            buffer.delete(&mut start, &mut end);
            buffer.insert(&mut start, &text);
            buffer.end_user_action();
        }
    }
}

glib::wrapper! {
    pub struct Proposal(ObjectSubclass<imp::Proposal>)
        @implements sourceview5::CompletionProposal;
}

impl Proposal {
    fn new(cand: Candidate) -> Self {
        let p: Self = glib::Object::new();
        p.imp().cand.replace(Some(cand));
        p
    }
}

glib::wrapper! {
    pub struct Provider(ObjectSubclass<imp::Provider>)
        @implements sourceview5::CompletionProvider;
}

impl Provider {
    fn new(vocab: Rc<Vocabulary>) -> Self {
        let p: Self = glib::Object::new();
        p.imp().vocab.replace(Some(vocab));
        p
    }
}
