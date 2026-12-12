//! Query-editor suggestions: keyword lists and the ranking logic.
//!
//! This module knows nothing about GTK. The editor hands it the text before
//! the cursor (plus the whole text, to resolve table aliases) and gets back the
//! candidates to show and how many characters the chosen one replaces.

use std::collections::HashMap;

/// The language a connection's Query tab speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    Postgres,
    TSql,
    MySql,
    Sqlite,
    Mongo,
    Redis,
    Kafka,
    Plain,
}

impl Syntax {
    pub fn is_sql(self) -> bool {
        matches!(self, Self::Postgres | Self::TSql | Self::MySql | Self::Sqlite)
    }

    /// GtkSourceView language id used for highlighting.
    pub fn language_id(self) -> Option<&'static str> {
        match self {
            Self::Postgres | Self::MySql | Self::Sqlite => Some("sql"),
            Self::TSql => Some("dbdeck-tsql"),
            Self::Mongo => Some("json"),
            Self::Redis => Some("dbdeck-redis"),
            Self::Kafka => Some("dbdeck-kafka"),
            Self::Plain => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Keyword,
    Function,
    Database,
    Schema,
    Table,
    View,
    Column,
    Collection,
    Key,
    Topic,
}

impl Kind {
    pub fn icon(self) -> &'static str {
        match self {
            Self::Keyword => "format-text-bold-symbolic",
            Self::Function => "system-run-symbolic",
            Self::Database => "drive-harddisk-symbolic",
            Self::Schema => "folder-symbolic",
            Self::Table | Self::Collection => "x-office-spreadsheet-symbolic",
            Self::View => "view-paged-symbolic",
            Self::Column => "text-x-generic-symbolic",
            Self::Key => "dialog-password-symbolic",
            Self::Topic => "mail-send-receive-symbolic",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Keyword => "keyword",
            Self::Function => "function",
            Self::Database => "database",
            Self::Schema => "schema",
            Self::Table => "table",
            Self::View => "view",
            Self::Column => "column",
            Self::Collection => "collection",
            Self::Key => "key",
            Self::Topic => "topic",
        }
    }
}

/// Something the editor can suggest.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub word: String,
    pub kind: Kind,
    /// Schema of a table, table of a column.
    pub parent: Option<String>,
    /// Shown dimmed after the word: a column type, a command's arguments, ...
    pub detail: String,
}

impl Candidate {
    pub fn new(word: impl Into<String>, kind: Kind) -> Self {
        Self {
            word: word.into(),
            kind,
            parent: None,
            detail: String::new(),
        }
    }

    pub fn parent(mut self, p: impl Into<String>) -> Self {
        self.parent = Some(p.into());
        self
    }

    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = d.into();
        self
    }
}

/// What to show for the current cursor position (the replaced text is
/// [`typed_prefix`]).
#[derive(Debug, Default)]
pub struct Suggestions {
    /// Indexes into the candidate list, best first.
    pub items: Vec<usize>,
}

const MAX_ITEMS: usize = 300;

/// Rank `cands` for a cursor at the end of `before`. `full` is the whole
/// editor text; `explicit` is true when the user asked (Ctrl+Space), which
/// allows suggestions with nothing typed yet.
pub fn suggest(
    syntax: Syntax,
    cands: &[Candidate],
    before: &str,
    full: &str,
    explicit: bool,
) -> Suggestions {
    match syntax {
        Syntax::Postgres | Syntax::TSql | Syntax::MySql | Syntax::Sqlite => suggest_sql(cands, before, full, explicit),
        Syntax::Mongo => suggest_mongo(cands, before, explicit),
        Syntax::Redis | Syntax::Kafka => suggest_commands(syntax, cands, before, explicit),
        Syntax::Plain => Suggestions::default(),
    }
}

/// The part of the word before the cursor that a suggestion replaces.
pub fn typed_prefix(syntax: Syntax, before: &str) -> &str {
    match syntax {
        Syntax::Postgres | Syntax::TSql | Syntax::MySql | Syntax::Sqlite => {
            tail(before, sql_word_char)
        }
        Syntax::Mongo => tail(before, mongo_word_char),
        Syntax::Redis | Syntax::Kafka => {
            tail(before, |c| !c.is_whitespace() && c != '"' && c != '\'')
        }
        Syntax::Plain => "",
    }
}

fn mongo_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '-')
}

/// Text to insert for `cand` in place of the typed `prefix`.
/// `quote_open` is true when an opening quote/bracket was already typed.
pub fn insert_text(syntax: Syntax, cand: &Candidate, prefix: &str, quote_open: bool) -> String {
    let w = &cand.word;
    match cand.kind {
        Kind::Keyword => {
            if !prefix.is_empty() && prefix.chars().all(|c| !c.is_uppercase()) {
                w.to_lowercase()
            } else {
                w.clone()
            }
        }
        Kind::Function => w.clone(),
        Kind::Key if !quote_open && w.chars().any(|c| c.is_whitespace() || c == '"') => {
            format!("\"{}\"", w.replace('\\', "\\\\").replace('"', "\\\""))
        }
        _ if quote_open => w.clone(),
        _ => match syntax {
            Syntax::Postgres if !plain_pg_ident(w) => format!("\"{}\"", w.replace('"', "\"\"")),
            Syntax::TSql if !plain_ms_ident(w) => format!("[{}]", w.replace(']', "]]")),
            Syntax::Sqlite if !plain_lite_ident(w) => format!("\"{}\"", w.replace('"', "\"\"")),
            Syntax::MySql if !plain_my_ident(w) => format!("`{}`", w.replace('`', "``")),
            _ => w.clone(),
        },
    }
}

fn plain_pg_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$')
        && !PG_RESERVED.contains(&s.to_ascii_uppercase().as_str())
}

fn plain_ms_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_alphabetic() || c == '_' || c == '@' || c == '#')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '@' | '$' | '#'))
}

fn plain_lite_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !PG_RESERVED.contains(&s.to_ascii_uppercase().as_str())
}

fn plain_my_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && !PG_RESERVED.contains(&s.to_ascii_uppercase().as_str())
}

/// Keywords that need quoting when used as a Postgres identifier.
const PG_RESERVED: &[&str] = &[
    "ALL",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "CASE",
    "CHECK",
    "COLUMN",
    "CONSTRAINT",
    "CREATE",
    "DEFAULT",
    "DESC",
    "DISTINCT",
    "DO",
    "ELSE",
    "END",
    "FALSE",
    "FOR",
    "FOREIGN",
    "FROM",
    "GRANT",
    "GROUP",
    "HAVING",
    "IN",
    "INTO",
    "LIMIT",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "PRIMARY",
    "REFERENCES",
    "SELECT",
    "TABLE",
    "THEN",
    "TO",
    "TRUE",
    "UNION",
    "UNIQUE",
    "USER",
    "USING",
    "WHEN",
    "WHERE",
    "WITH",
];

// ───────────────────────────── matching ─────────────────────────────

/// 0 = prefix match, 1 = substring match, None = no match.
fn match_score(word: &str, prefix: &str, case_sensitive: bool) -> Option<u8> {
    if prefix.is_empty() {
        return Some(0);
    }
    let (w, p) = if case_sensitive {
        (word.to_string(), prefix.to_string())
    } else {
        (word.to_lowercase(), prefix.to_lowercase())
    };
    if w.starts_with(&p) {
        Some(0)
    } else if p.chars().count() >= 2 && w.contains(&p) {
        Some(1)
    } else {
        None
    }
}

/// Sort by (match score, kind rank, length, word), drop duplicates and words
/// identical to what is already typed, and cap the list.
fn rank(
    cands: &[Candidate],
    picked: impl Iterator<Item = (usize, u8)>,
    kind_rank: impl Fn(Kind) -> u8,
    prefix: &str,
) -> Vec<usize> {
    let mut v: Vec<(u8, u8, usize, String, usize)> = picked
        .filter(|&(i, _)| !cands[i].word.eq_ignore_ascii_case(prefix))
        .map(|(i, s)| {
            let c = &cands[i];
            (s, kind_rank(c.kind), c.word.len(), c.word.to_lowercase(), i)
        })
        .collect();
    v.sort();
    let mut seen = std::collections::HashSet::new();
    v.into_iter()
        .filter(|t| seen.insert((t.3.clone(), cands[t.4].kind, cands[t.4].parent.clone())))
        .map(|t| t.4)
        .take(MAX_ITEMS)
        .collect()
}

/// Trailing characters of `s` accepted by `ok`.
fn tail(s: &str, ok: impl Fn(char) -> bool) -> &str {
    let start = s
        .char_indices()
        .rev()
        .take_while(|&(_, c)| ok(c))
        .last()
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    &s[start..]
}

// ───────────────────────────── SQL ─────────────────────────────

fn sql_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '@' | '#')
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let inner = s
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .or_else(|| s.strip_prefix('[').and_then(|x| x.strip_suffix(']')))
        .unwrap_or(s);
    inner.to_string()
}

/// The identifier before a `.` that precedes the typed prefix, e.g. `b` in `b.ti`.
fn qualifier(before_prefix: &str) -> Option<String> {
    let rest = before_prefix.strip_suffix('.')?;
    let q = if let Some(r) = rest.strip_suffix('"') {
        let start = r.rfind('"')?;
        &r[start + 1..]
    } else if let Some(r) = rest.strip_suffix(']') {
        let start = r.rfind('[')?;
        &r[start + 1..]
    } else {
        tail(rest, sql_word_char)
    };
    (!q.is_empty()).then(|| q.to_string())
}

/// Identifier-ish tokens (with dots and quotes kept together) and single
/// punctuation characters. String literals and comments are skipped.
fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if !cur.is_empty() {
            out.push(std::mem::take(cur));
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                flush(&mut cur, &mut out);
                for d in chars.by_ref() {
                    if d == '\'' {
                        break;
                    }
                }
            }
            '-' if chars.peek() == Some(&'-') => {
                flush(&mut cur, &mut out);
                for d in chars.by_ref() {
                    if d == '\n' {
                        break;
                    }
                }
            }
            '"' => {
                cur.push(c);
                for d in chars.by_ref() {
                    cur.push(d);
                    if d == '"' {
                        break;
                    }
                }
            }
            '[' => {
                cur.push(c);
                for d in chars.by_ref() {
                    cur.push(d);
                    if d == ']' {
                        break;
                    }
                }
            }
            c if sql_word_char(c) || c == '.' => cur.push(c),
            c if c.is_whitespace() => flush(&mut cur, &mut out),
            c => {
                flush(&mut cur, &mut out);
                out.push(c.to_string());
            }
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// Words that end a table reference instead of naming an alias.
const NOT_ALIAS: &[&str] = &[
    "WHERE",
    "ON",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "FULL",
    "CROSS",
    "NATURAL",
    "GROUP",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "SET",
    "VALUES",
    "USING",
    "WITH",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "HAVING",
    "SELECT",
    "RETURNING",
    "OUTPUT",
    "WINDOW",
    "DEFAULT",
    "APPLY",
    "GO",
];

/// alias (lowercase) → table name, plus every referenced table → itself.
/// Covers `FROM a x, b AS y JOIN c ON ...`, `UPDATE t`, `INSERT INTO t`.
pub fn table_aliases(text: &str) -> HashMap<String, String> {
    let toks = tokens(text);
    let mut map = HashMap::new();
    let is_ident = |t: &str| {
        t.chars()
            .next()
            .is_some_and(|c| sql_word_char(c) || c == '"' || c == '[')
    };
    let mut i = 0;
    while i < toks.len() {
        let kw = toks[i].to_ascii_uppercase();
        let from = kw == "FROM";
        if !(from || kw == "JOIN" || kw == "UPDATE" || kw == "INTO") {
            i += 1;
            continue;
        }
        i += 1;
        while let Some(name) = toks.get(i).filter(|t| is_ident(t)) {
            let table = unquote(last_segment(name));
            if table.eq_ignore_ascii_case("SELECT") {
                break;
            }
            map.insert(table.to_lowercase(), table.clone());
            i += 1;
            let mut alias = toks.get(i).cloned();
            if alias
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case("AS"))
            {
                i += 1;
                alias = toks.get(i).cloned();
            }
            if let Some(a) = alias
                .filter(|a| is_ident(a) && !NOT_ALIAS.contains(&a.to_ascii_uppercase().as_str()))
            {
                map.insert(unquote(&a).to_lowercase(), table);
                i += 1;
            }
            if from && toks.get(i).map(String::as_str) == Some(",") {
                i += 1;
                continue;
            }
            break;
        }
    }
    map
}

/// `c` in `a.b.c`, respecting quotes.
fn last_segment(name: &str) -> &str {
    let mut depth_quote = false;
    let mut depth_bracket = false;
    let mut start = 0;
    for (i, c) in name.char_indices() {
        match c {
            '"' => depth_quote = !depth_quote,
            '[' => depth_bracket = true,
            ']' => depth_bracket = false,
            '.' if !depth_quote && !depth_bracket => start = i + 1,
            _ => {}
        }
    }
    &name[start..]
}

/// The keyword right before the word being typed, uppercased.
fn previous_word(before_prefix: &str) -> String {
    let t = before_prefix.trim_end();
    tail(t, |c| c.is_alphanumeric() || c == '_').to_ascii_uppercase()
}

fn suggest_sql(cands: &[Candidate], before: &str, full: &str, explicit: bool) -> Suggestions {
    let prefix = tail(before, sql_word_char);
    let before_prefix = &before[..before.len() - prefix.len()];
    let aliases = table_aliases(full);

    if let Some(q) = qualifier(before_prefix) {
        let q = q.to_lowercase();
        let table = aliases
            .get(&q)
            .map(|t| t.to_lowercase())
            .unwrap_or(q.clone());
        let picked = cands.iter().enumerate().filter_map(|(i, c)| {
            let parent = c.parent.as_deref()?.to_lowercase();
            let fits = match c.kind {
                Kind::Column => parent == table,
                Kind::Table | Kind::View | Kind::Function => parent == q,
                _ => false,
            };
            if !fits {
                return None;
            }
            match_score(&c.word, prefix, false).map(|s| (i, s))
        });
        let items = rank(cands, picked, |k| (k != Kind::Column) as u8, prefix);
        return Suggestions { items };
    }

    if prefix.is_empty() && !explicit {
        return Suggestions::default();
    }
    let referenced: Vec<String> = aliases.values().map(|t| t.to_lowercase()).collect();
    let table_context = matches!(
        previous_word(before_prefix).as_str(),
        "FROM" | "JOIN" | "INTO" | "UPDATE" | "TABLE" | "EXISTS"
    );
    let picked = cands.iter().enumerate().filter_map(|(i, c)| {
        let p = c.parent.as_deref().unwrap_or_default().to_lowercase();
        if c.kind == Kind::Column && (table_context || !referenced.contains(&p)) {
            return None;
        }
        // `sys.*` and `information_schema.*` must be qualified (pg_catalog is on the search path).
        if c.kind == Kind::View && matches!(p.as_str(), "sys" | "information_schema") {
            return None;
        }
        match_score(&c.word, prefix, false).map(|s| (i, s))
    });
    let kind_rank = |k: Kind| -> u8 {
        if table_context {
            match k {
                Kind::Table | Kind::View => 0,
                Kind::Schema => 1,
                Kind::Function => 2,
                _ => 3,
            }
        } else {
            match k {
                Kind::Column => 0,
                Kind::Keyword => 1,
                Kind::Table | Kind::View => 2,
                Kind::Function => 3,
                _ => 4,
            }
        }
    };
    Suggestions {
        items: rank(cands, picked, kind_rank, prefix),
    }
}

// ───────────────────────────── MongoDB ─────────────────────────────

fn suggest_mongo(cands: &[Candidate], before: &str, explicit: bool) -> Suggestions {
    let prefix = tail(before, mongo_word_char);
    if prefix.is_empty() && !explicit {
        return Suggestions::default();
    }
    let before_prefix = &before[..before.len() - prefix.len()];
    // `"find": "us|` is a value position: collections first.
    let value = before_prefix
        .trim_end_matches('"')
        .trim_end()
        .ends_with(':');
    let picked = cands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| match_score(&c.word, prefix, false).map(|s| (i, s)));
    let kind_rank = |k: Kind| -> u8 {
        match (value, k) {
            (true, Kind::Collection) | (false, Kind::Keyword) => 0,
            _ => 1,
        }
    };
    Suggestions {
        items: rank(cands, picked, kind_rank, prefix),
    }
}

// ───────────────────────────── Redis / Kafka ─────────────────────────────

fn suggest_commands(
    syntax: Syntax,
    cands: &[Candidate],
    before: &str,
    explicit: bool,
) -> Suggestions {
    let line = before.rsplit('\n').next().unwrap_or_default();
    let prefix = tail(line, |c| !c.is_whitespace() && c != '"' && c != '\'');
    let earlier: Vec<&str> = line[..line.len() - prefix.len()]
        .split_whitespace()
        .collect();
    if prefix.is_empty() && !explicit {
        return Suggestions::default();
    }
    let want = if earlier.is_empty() {
        Kind::Keyword
    } else if syntax == Syntax::Redis {
        Kind::Key
    } else {
        // Kafka: only the topic argument right after the command.
        let takes_topic = matches!(
            earlier[0],
            "describe" | "consume" | "produce" | "delete-topic"
        );
        if earlier.len() == 1 && takes_topic {
            Kind::Topic
        } else {
            return Suggestions::default();
        }
    };
    let case_sensitive = want != Kind::Keyword;
    let picked = cands.iter().enumerate().filter_map(|(i, c)| {
        (c.kind == want)
            .then(|| match_score(&c.word, prefix, case_sensitive))
            .flatten()
            .map(|s| (i, s))
    });
    Suggestions {
        items: rank(cands, picked, |_| 0, prefix),
    }
}

// ───────────────────────────── keyword lists ─────────────────────────────

const SQL_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "EXISTS",
    "BETWEEN",
    "LIKE",
    "AS",
    "ON",
    "JOIN",
    "INNER JOIN",
    "LEFT JOIN",
    "RIGHT JOIN",
    "FULL OUTER JOIN",
    "CROSS JOIN",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "DISTINCT",
    "UNION",
    "UNION ALL",
    "INTERSECT",
    "EXCEPT",
    "INSERT INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE FROM",
    "CREATE",
    "ALTER",
    "DROP",
    "TABLE",
    "VIEW",
    "INDEX",
    "UNIQUE",
    "PRIMARY KEY",
    "FOREIGN KEY",
    "REFERENCES",
    "DEFAULT",
    "CHECK",
    "CONSTRAINT",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "ASC",
    "DESC",
    "WITH",
    "TRUNCATE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "TRANSACTION",
    "GRANT",
    "REVOKE",
    "DATABASE",
    "SCHEMA",
    "FUNCTION",
    "PROCEDURE",
    "TRIGGER",
    "IF",
    "ALL",
    "ANY",
    "SOME",
    "ADD",
    "COLUMN",
    "RENAME",
    "TO",
    "CASCADE",
    "OVER",
    "PARTITION BY",
    "ROWS",
    "TRUE",
    "FALSE",
];

const SQL_FUNCTIONS: &[&str] = &[
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "COALESCE",
    "NULLIF",
    "CAST",
    "LOWER",
    "UPPER",
    "TRIM",
    "SUBSTRING",
    "REPLACE",
    "ROUND",
    "ABS",
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
    "LAG",
    "LEAD",
    "CURRENT_DATE",
    "CURRENT_TIMESTAMP",
];

const PG_KEYWORDS: &[&str] = &[
    "LIMIT",
    "OFFSET",
    "ILIKE",
    "RETURNING",
    "ON CONFLICT",
    "DO NOTHING",
    "DO UPDATE",
    "EXPLAIN",
    "EXPLAIN ANALYZE",
    "VACUUM",
    "ANALYZE",
    "MATERIALIZED VIEW",
    "SEQUENCE",
    "EXTENSION",
    "RECURSIVE",
    "LATERAL",
    "FILTER",
    "IF NOT EXISTS",
    "IF EXISTS",
    "SERIAL",
    "BIGSERIAL",
    "INTEGER",
    "BIGINT",
    "SMALLINT",
    "NUMERIC",
    "TEXT",
    "VARCHAR",
    "BOOLEAN",
    "TIMESTAMPTZ",
    "TIMESTAMP",
    "DATE",
    "INTERVAL",
    "JSONB",
    "JSON",
    "UUID",
    "BYTEA",
    "GENERATED ALWAYS AS IDENTITY",
    "SHOW",
    "COPY",
];

const PG_FUNCTIONS: &[&str] = &[
    "now",
    "string_agg",
    "array_agg",
    "jsonb_build_object",
    "json_agg",
    "jsonb_agg",
    "to_char",
    "to_timestamp",
    "date_trunc",
    "extract",
    "age",
    "generate_series",
    "gen_random_uuid",
    "pg_size_pretty",
    "pg_total_relation_size",
    "pg_relation_size",
    "pg_database_size",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "format",
    "concat",
    "concat_ws",
    "length",
    "split_part",
    "regexp_replace",
    "unnest",
    "greatest",
    "least",
];

const MS_KEYWORDS: &[&str] = &[
    "TOP",
    "GO",
    "EXEC",
    "DECLARE",
    "PRINT",
    "IDENTITY",
    "NOLOCK",
    "WITH (NOLOCK)",
    "OUTPUT",
    "MERGE",
    "OFFSET",
    "FETCH NEXT",
    "ROWS ONLY",
    "CROSS APPLY",
    "OUTER APPLY",
    "USE",
    "SET NOCOUNT ON",
    "BEGIN TRY",
    "END TRY",
    "BEGIN CATCH",
    "END CATCH",
    "RAISERROR",
    "THROW",
    "INT",
    "BIGINT",
    "SMALLINT",
    "TINYINT",
    "BIT",
    "DECIMAL",
    "NVARCHAR",
    "VARCHAR",
    "NCHAR",
    "DATETIME2",
    "DATETIME",
    "DATE",
    "UNIQUEIDENTIFIER",
    "VARBINARY",
    "MAX",
];

const MS_FUNCTIONS: &[&str] = &[
    "GETDATE",
    "SYSDATETIME",
    "GETUTCDATE",
    "ISNULL",
    "NEWID",
    "TRY_CAST",
    "CONVERT",
    "TRY_CONVERT",
    "LEN",
    "DATEADD",
    "DATEDIFF",
    "DATEPART",
    "FORMAT",
    "STRING_AGG",
    "CONCAT",
    "OBJECT_ID",
    "OBJECT_NAME",
    "DB_NAME",
    "SCHEMA_NAME",
    "SCOPE_IDENTITY",
    "@@ROWCOUNT",
    "@@VERSION",
    "@@SPID",
    "sp_help",
    "sp_helptext",
    "sp_who2",
    "sp_columns",
];

const MONGO_COMMANDS: &[&str] = &[
    "find",
    "aggregate",
    "count",
    "distinct",
    "insert",
    "update",
    "delete",
    "findAndModify",
    "create",
    "drop",
    "createIndexes",
    "dropIndexes",
    "listIndexes",
    "listCollections",
    "listDatabases",
    "dbStats",
    "collStats",
    "explain",
    "serverStatus",
    "currentOp",
    "killOp",
    "renameCollection",
    "hello",
    "ping",
    "buildInfo",
];

const MONGO_KEYS: &[&str] = &[
    "filter",
    "projection",
    "sort",
    "limit",
    "skip",
    "batchSize",
    "pipeline",
    "cursor",
    "documents",
    "updates",
    "deletes",
    "q",
    "u",
    "multi",
    "upsert",
    "query",
    "key",
    "indexes",
    "name",
    "unique",
    "hint",
    "collation",
    "allowDiskUse",
    "comment",
];

const MONGO_OPERATORS: &[&str] = &[
    "$match",
    "$group",
    "$project",
    "$sort",
    "$limit",
    "$skip",
    "$lookup",
    "$unwind",
    "$addFields",
    "$set",
    "$unset",
    "$count",
    "$facet",
    "$replaceRoot",
    "$sample",
    "$out",
    "$merge",
    "$collStats",
    "$indexStats",
    "$eq",
    "$ne",
    "$gt",
    "$gte",
    "$lt",
    "$lte",
    "$in",
    "$nin",
    "$and",
    "$or",
    "$not",
    "$nor",
    "$exists",
    "$type",
    "$regex",
    "$elemMatch",
    "$size",
    "$all",
    "$sum",
    "$avg",
    "$min",
    "$max",
    "$first",
    "$last",
    "$push",
    "$addToSet",
    "$inc",
    "$push",
    "$pull",
    "$each",
    "$toString",
    "$toInt",
    "$dateToString",
    "$concat",
    "$ifNull",
    "$cond",
];

/// Redis commands with a short argument hint.
const REDIS_COMMANDS: &[(&str, &str)] = &[
    ("GET", "key"),
    ("SET", "key value [EX seconds] [NX|XX]"),
    ("DEL", "key [key ...]"),
    ("EXISTS", "key [key ...]"),
    ("EXPIRE", "key seconds"),
    ("TTL", "key"),
    ("PERSIST", "key"),
    ("TYPE", "key"),
    ("RENAME", "key newkey"),
    ("KEYS", "pattern"),
    ("SCAN", "cursor [MATCH pattern] [COUNT n]"),
    ("INCR", "key"),
    ("INCRBY", "key increment"),
    ("DECR", "key"),
    ("APPEND", "key value"),
    ("STRLEN", "key"),
    ("MGET", "key [key ...]"),
    ("MSET", "key value [key value ...]"),
    ("HGET", "key field"),
    ("HSET", "key field value [field value ...]"),
    ("HGETALL", "key"),
    ("HDEL", "key field [field ...]"),
    ("HKEYS", "key"),
    ("HVALS", "key"),
    ("HLEN", "key"),
    ("HSCAN", "key cursor [MATCH pattern]"),
    ("LPUSH", "key value [value ...]"),
    ("RPUSH", "key value [value ...]"),
    ("LPOP", "key"),
    ("RPOP", "key"),
    ("LRANGE", "key start stop"),
    ("LLEN", "key"),
    ("SADD", "key member [member ...]"),
    ("SREM", "key member [member ...]"),
    ("SMEMBERS", "key"),
    ("SISMEMBER", "key member"),
    ("SCARD", "key"),
    ("ZADD", "key score member [score member ...]"),
    ("ZRANGE", "key start stop [WITHSCORES]"),
    ("ZREVRANGE", "key start stop [WITHSCORES]"),
    ("ZRANGEBYSCORE", "key min max [WITHSCORES]"),
    ("ZREM", "key member [member ...]"),
    ("ZSCORE", "key member"),
    ("ZCARD", "key"),
    ("XADD", "key * field value [field value ...]"),
    ("XRANGE", "key start end [COUNT n]"),
    ("XLEN", "key"),
    ("JSON.GET", "key [path]"),
    ("JSON.SET", "key path value"),
    ("PUBLISH", "channel message"),
    ("OBJECT", "ENCODING|IDLETIME|FREQ key"),
    ("MEMORY", "USAGE key"),
    ("DBSIZE", ""),
    ("INFO", "[section]"),
    ("CONFIG", "GET|SET parameter [value]"),
    ("CLIENT", "LIST|KILL ..."),
    ("SLOWLOG", "GET [n]"),
    ("PING", ""),
    ("FLUSHDB", ""),
    ("FLUSHALL", ""),
    ("BGSAVE", ""),
    ("BGREWRITEAOF", ""),
    ("SELECT", "index"),
];

const KAFKA_COMMANDS: &[(&str, &str)] = &[
    ("topics", ""),
    ("describe", "<topic>"),
    ("consume", "<topic> [count] [partition]"),
    ("produce", "<topic> <value> [key] [partition]"),
    ("create-topic", "<name> [partitions] [replication]"),
    ("delete-topic", "<name>"),
];

/// System catalog views worth suggesting after `schema.`.
const PG_CATALOG: &[(&str, &str)] = &[
    ("pg_catalog", "pg_stat_activity"),
    ("pg_catalog", "pg_stat_user_tables"),
    ("pg_catalog", "pg_stat_user_indexes"),
    ("pg_catalog", "pg_statio_user_tables"),
    ("pg_catalog", "pg_locks"),
    ("pg_catalog", "pg_tables"),
    ("pg_catalog", "pg_views"),
    ("pg_catalog", "pg_indexes"),
    ("pg_catalog", "pg_matviews"),
    ("pg_catalog", "pg_sequences"),
    ("pg_catalog", "pg_database"),
    ("pg_catalog", "pg_roles"),
    ("pg_catalog", "pg_settings"),
    ("pg_catalog", "pg_extension"),
    ("pg_catalog", "pg_class"),
    ("pg_catalog", "pg_namespace"),
    ("pg_catalog", "pg_attribute"),
    ("pg_catalog", "pg_constraint"),
    ("pg_catalog", "pg_proc"),
    ("information_schema", "tables"),
    ("information_schema", "columns"),
    ("information_schema", "views"),
    ("information_schema", "schemata"),
    ("information_schema", "routines"),
    ("information_schema", "table_constraints"),
    ("information_schema", "key_column_usage"),
];

const MS_CATALOG: &[(&str, &str)] = &[
    ("sys", "tables"),
    ("sys", "columns"),
    ("sys", "objects"),
    ("sys", "schemas"),
    ("sys", "views"),
    ("sys", "procedures"),
    ("sys", "indexes"),
    ("sys", "index_columns"),
    ("sys", "foreign_keys"),
    ("sys", "key_constraints"),
    ("sys", "check_constraints"),
    ("sys", "triggers"),
    ("sys", "types"),
    ("sys", "databases"),
    ("sys", "master_files"),
    ("sys", "database_files"),
    ("sys", "server_principals"),
    ("sys", "database_principals"),
    ("sys", "sql_modules"),
    ("sys", "partitions"),
    ("sys", "dm_exec_sessions"),
    ("sys", "dm_exec_requests"),
    ("sys", "dm_exec_connections"),
    ("sys", "dm_exec_query_stats"),
    ("sys", "dm_db_partition_stats"),
    ("sys", "dm_db_index_usage_stats"),
    ("sys", "dm_os_wait_stats"),
    ("sys", "dm_tran_locks"),
    ("INFORMATION_SCHEMA", "TABLES"),
    ("INFORMATION_SCHEMA", "COLUMNS"),
    ("INFORMATION_SCHEMA", "ROUTINES"),
];

const MY_KEYWORDS: &[&str] = &[
    "LIMIT",
    "OFFSET",
    "USE",
    "SHOW DATABASES",
    "SHOW TABLES",
    "SHOW COLUMNS FROM",
    "SHOW CREATE TABLE",
    "SHOW INDEX FROM",
    "SHOW PROCESSLIST",
    "SHOW VARIABLES",
    "SHOW STATUS",
    "DESCRIBE",
    "EXPLAIN",
    "EXPLAIN ANALYZE",
    "ANALYZE TABLE",
    "OPTIMIZE TABLE",
    "CHECK TABLE",
    "REPAIR TABLE",
    "AUTO_INCREMENT",
    "ENGINE",
    "CHARSET",
    "COLLATE",
    "ON DUPLICATE KEY UPDATE",
    "REPLACE INTO",
    "INSERT IGNORE",
    "IF NOT EXISTS",
    "IF EXISTS",
    "PROCEDURE",
    "CALL",
    "DELIMITER",
    "UNSIGNED",
    "TINYINT",
    "INT",
    "BIGINT",
    "DECIMAL",
    "VARCHAR",
    "TEXT",
    "LONGTEXT",
    "BLOB",
    "DATETIME",
    "TIMESTAMP",
    "DATE",
    "JSON",
    "ENUM",
    "RECURSIVE",
];

const MY_FUNCTIONS: &[&str] = &[
    "now",
    "curdate",
    "date_format",
    "str_to_date",
    "date_add",
    "date_sub",
    "datediff",
    "timestampdiff",
    "unix_timestamp",
    "from_unixtime",
    "concat",
    "concat_ws",
    "group_concat",
    "ifnull",
    "if",
    "length",
    "char_length",
    "substring_index",
    "replace",
    "lpad",
    "rpad",
    "json_extract",
    "json_object",
    "json_arrayagg",
    "json_unquote",
    "last_insert_id",
    "found_rows",
    "uuid",
    "database",
    "version",
    "greatest",
    "least",
];

const MY_CATALOG: &[(&str, &str)] = &[
    ("information_schema", "TABLES"),
    ("information_schema", "COLUMNS"),
    ("information_schema", "VIEWS"),
    ("information_schema", "SCHEMATA"),
    ("information_schema", "ROUTINES"),
    ("information_schema", "STATISTICS"),
    ("information_schema", "TRIGGERS"),
    ("information_schema", "TABLE_CONSTRAINTS"),
    ("information_schema", "KEY_COLUMN_USAGE"),
    ("information_schema", "PROCESSLIST"),
    ("performance_schema", "threads"),
    ("mysql", "user"),
];

const LITE_KEYWORDS: &[&str] = &[
    "LIMIT",
    "OFFSET",
    "PRAGMA",
    "ATTACH DATABASE",
    "DETACH DATABASE",
    "VACUUM",
    "ANALYZE",
    "REINDEX",
    "EXPLAIN QUERY PLAN",
    "AUTOINCREMENT",
    "WITHOUT ROWID",
    "STRICT",
    "INSERT OR REPLACE",
    "INSERT OR IGNORE",
    "ON CONFLICT",
    "DO NOTHING",
    "DO UPDATE",
    "RETURNING",
    "IF NOT EXISTS",
    "IF EXISTS",
    "RECURSIVE",
    "GLOB",
    "INTEGER",
    "REAL",
    "TEXT",
    "BLOB",
    "NUMERIC",
    "table_info",
    "index_list",
    "foreign_key_list",
    "integrity_check",
    "journal_mode",
    "foreign_keys",
];

const LITE_FUNCTIONS: &[&str] = &[
    "datetime",
    "date",
    "time",
    "julianday",
    "strftime",
    "unixepoch",
    "ifnull",
    "iif",
    "instr",
    "length",
    "printf",
    "format",
    "replace",
    "substr",
    "group_concat",
    "json_extract",
    "json_object",
    "json_group_array",
    "typeof",
    "random",
    "hex",
    "quote",
    "last_insert_rowid",
    "changes",
    "total",
    "sqlite_version",
];

const LITE_CATALOG: &[(&str, &str)] = &[
    ("main", "sqlite_schema"),
    ("main", "sqlite_master"),
    ("main", "sqlite_sequence"),
];

/// The built-in vocabulary of a syntax.
pub fn keywords(syntax: Syntax) -> Vec<Candidate> {
    let kw = |w: &&str| Candidate::new(*w, Kind::Keyword);
    let func = |w: &&str| Candidate::new(*w, Kind::Function);
    let with_hint = |(w, d): &(&str, &str)| Candidate::new(*w, Kind::Keyword).detail(*d);
    let catalog = |(schema, view): &(&str, &str)| {
        Candidate::new(*view, Kind::View)
            .parent(*schema)
            .detail(*schema)
    };
    match syntax {
        Syntax::Postgres => SQL_KEYWORDS
            .iter()
            .chain(PG_KEYWORDS)
            .map(kw)
            .chain(SQL_FUNCTIONS.iter().chain(PG_FUNCTIONS).map(func))
            .chain(PG_CATALOG.iter().map(catalog))
            .collect(),
        Syntax::TSql => SQL_KEYWORDS
            .iter()
            .chain(MS_KEYWORDS)
            .map(kw)
            .chain(SQL_FUNCTIONS.iter().chain(MS_FUNCTIONS).map(func))
            .chain(MS_CATALOG.iter().map(catalog))
            .collect(),
        Syntax::MySql => SQL_KEYWORDS
            .iter()
            .chain(MY_KEYWORDS)
            .map(kw)
            .chain(SQL_FUNCTIONS.iter().chain(MY_FUNCTIONS).map(func))
            .chain(MY_CATALOG.iter().map(catalog))
            .collect(),
        Syntax::Sqlite => SQL_KEYWORDS
            .iter()
            .chain(LITE_KEYWORDS)
            .map(kw)
            .chain(SQL_FUNCTIONS.iter().chain(LITE_FUNCTIONS).map(func))
            .chain(LITE_CATALOG.iter().map(catalog))
            .collect(),
        Syntax::Mongo => MONGO_COMMANDS
            .iter()
            .chain(MONGO_KEYS)
            .chain(MONGO_OPERATORS)
            .map(kw)
            .collect(),
        Syntax::Redis => REDIS_COMMANDS.iter().map(with_hint).collect(),
        Syntax::Kafka => KAFKA_COMMANDS.iter().map(with_hint).collect(),
        Syntax::Plain => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg_cands() -> Vec<Candidate> {
        let mut v = keywords(Syntax::Postgres);
        v.push(Candidate::new("public", Kind::Schema));
        v.push(Candidate::new("book", Kind::Table).parent("public"));
        v.push(Candidate::new("author", Kind::Table).parent("public"));
        v.push(Candidate::new("Order Items", Kind::Table).parent("public"));
        v.push(
            Candidate::new("title", Kind::Column)
                .parent("book")
                .detail("text"),
        );
        v.push(
            Candidate::new("author_id", Kind::Column)
                .parent("book")
                .detail("integer"),
        );
        v.push(
            Candidate::new("name", Kind::Column)
                .parent("author")
                .detail("text"),
        );
        v
    }

    fn words(cands: &[Candidate], s: &Suggestions) -> Vec<String> {
        s.items.iter().map(|&i| cands[i].word.clone()).collect()
    }

    #[test]
    fn keywords_match_prefix_case_insensitively() {
        let c = pg_cands();
        let s = suggest(Syntax::Postgres, &c, "sel", "sel", false);
        assert_eq!(words(&c, &s).first().map(String::as_str), Some("SELECT"));
        assert_eq!(typed_prefix(Syntax::Postgres, "SELECT x, sel"), "sel");
        assert_eq!(
            insert_text(Syntax::Postgres, &c[s.items[0]], "sel", false),
            "select"
        );
        assert_eq!(
            insert_text(Syntax::Postgres, &c[s.items[0]], "SEL", false),
            "SELECT"
        );
    }

    #[test]
    fn nothing_typed_needs_explicit_request() {
        let c = pg_cands();
        assert!(
            suggest(Syntax::Postgres, &c, "SELECT ", "SELECT ", false)
                .items
                .is_empty()
        );
        assert!(
            !suggest(Syntax::Postgres, &c, "SELECT ", "SELECT ", true)
                .items
                .is_empty()
        );
    }

    #[test]
    fn tables_come_first_after_from() {
        let c = pg_cands();
        let s = suggest(
            Syntax::Postgres,
            &c,
            "SELECT * FROM a",
            "SELECT * FROM a",
            false,
        );
        assert_eq!(words(&c, &s)[0], "author");
        // Columns are not offered as table names.
        assert!(!words(&c, &s).contains(&"author_id".to_string()));
    }

    #[test]
    fn alias_dot_lists_that_tables_columns() {
        let c = pg_cands();
        let full = "SELECT b. FROM public.book AS b JOIN author a ON a.name = b.title";
        let s = suggest(Syntax::Postgres, &c, "SELECT b.", full, false);
        assert_eq!(words(&c, &s), ["title", "author_id"]);
        let s = suggest(Syntax::Postgres, &c, "SELECT a.n", full, false);
        assert_eq!(words(&c, &s), ["name"]);
        let s = suggest(Syntax::Postgres, &c, "SELECT * FROM public.bo", full, false);
        assert_eq!(words(&c, &s), ["book"]);
    }

    #[test]
    fn columns_of_referenced_tables_only() {
        let c = pg_cands();
        let full = "SELECT ti FROM book";
        let s = suggest(Syntax::Postgres, &c, "SELECT ti", full, false);
        assert_eq!(words(&c, &s)[0], "title");
        let s = suggest(Syntax::Postgres, &c, "SELECT na", full, false);
        assert!(!words(&c, &s).contains(&"name".to_string()));
    }

    #[test]
    fn aliases_from_comma_lists_and_dml() {
        let m = table_aliases("select * from a x, \"B\" y where 1 = 1; update c set q = 1");
        assert_eq!(m.get("x").map(String::as_str), Some("a"));
        assert_eq!(m.get("y").map(String::as_str), Some("B"));
        assert_eq!(m.get("c").map(String::as_str), Some("c"));
        assert!(!m.contains_key("set"));
        let m = table_aliases("SELECT 1 FROM [dbo].[Order Lines] ol WHERE x = 'from z'");
        assert_eq!(m.get("ol").map(String::as_str), Some("Order Lines"));
        assert!(!m.contains_key("z"));
    }

    #[test]
    fn identifiers_are_quoted_when_needed() {
        let t = Candidate::new("Order Items", Kind::Table);
        assert_eq!(
            insert_text(Syntax::Postgres, &t, "", false),
            "\"Order Items\""
        );
        assert_eq!(insert_text(Syntax::TSql, &t, "", false), "[Order Items]");
        assert_eq!(insert_text(Syntax::Postgres, &t, "", true), "Order Items");
        let u = Candidate::new("user", Kind::Table);
        assert_eq!(insert_text(Syntax::Postgres, &u, "", false), "\"user\"");
        let b = Candidate::new("book", Kind::Table);
        assert_eq!(insert_text(Syntax::Postgres, &b, "", false), "book");
    }

    #[test]
    fn catalog_views_after_schema_dot() {
        let c = keywords(Syntax::TSql);
        let s = suggest(Syntax::TSql, &c, "SELECT * FROM sys.dm_exec_s", "", false);
        assert_eq!(words(&c, &s), ["dm_exec_sessions"]);
        // Not offered without the qualifier.
        let s = suggest(Syntax::TSql, &c, "SELECT * FROM dm_exec_s", "", false);
        assert!(s.items.is_empty());
    }

    #[test]
    fn redis_commands_then_keys() {
        let mut c = keywords(Syntax::Redis);
        c.push(Candidate::new("user:1", Kind::Key));
        c.push(Candidate::new("user:2", Kind::Key));
        c.push(Candidate::new("hits", Kind::Key));
        let s = suggest(Syntax::Redis, &c, "hge", "hge", false);
        assert_eq!(words(&c, &s), ["HGET", "HGETALL"]);
        let s = suggest(Syntax::Redis, &c, "PING\nHGETALL user:", "", false);
        assert_eq!(words(&c, &s), ["user:1", "user:2"]);
        assert_eq!(typed_prefix(Syntax::Redis, "PING\nHGETALL user:"), "user:");
    }

    #[test]
    fn kafka_topic_after_command() {
        let mut c = keywords(Syntax::Kafka);
        c.push(Candidate::new("orders", Kind::Topic));
        let s = suggest(Syntax::Kafka, &c, "consume or", "", false);
        assert_eq!(words(&c, &s), ["orders"]);
        let s = suggest(Syntax::Kafka, &c, "consume orders 5", "", false);
        assert!(s.items.is_empty());
        let s = suggest(Syntax::Kafka, &c, "pro", "", false);
        assert_eq!(words(&c, &s), ["produce"]);
    }

    #[test]
    fn mongo_values_prefer_collections() {
        let mut c = keywords(Syntax::Mongo);
        c.push(Candidate::new("fines", Kind::Collection));
        let s = suggest(Syntax::Mongo, &c, r#"{"find": "fi"#, "", false);
        assert_eq!(words(&c, &s)[0], "fines");
        let s = suggest(Syntax::Mongo, &c, r#"{"find": "fines", "fi"#, "", false);
        let w = words(&c, &s);
        assert_eq!(w[..2], ["find", "filter"]);
        let pos = |x: &str| w.iter().position(|y| y == x);
        assert!(pos("fines") > pos("filter"));
        let s = suggest(Syntax::Mongo, &c, r#"{"$mat"#, "", false);
        assert_eq!(words(&c, &s), ["$match"]);
    }
}
