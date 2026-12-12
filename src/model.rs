//! Shared data types passed between drivers and the UI.

use serde::Deserialize;

/// What a browser node represents. Decides its icon, whether it can be
/// filtered away and which context-menu entries it gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Connection,
    Database,
    Schema,
    /// Grouping node such as "Tables" or "Indexes".
    Folder,
    Table,
    View,
    MatView,
    Function,
    Procedure,
    Sequence,
    Column,
    /// Column that is part of the primary key.
    KeyColumn,
    Index,
    Constraint,
    Trigger,
    Collection,
    Key,
    Topic,
    Partition,
    /// "Loading…" / "(empty)" rows.
    Placeholder,
    Error,
}

impl NodeKind {
    pub fn icon(self) -> &'static str {
        match self {
            Self::Connection => "network-server-symbolic",
            Self::Database => "drive-harddisk-symbolic",
            Self::Schema => "folder-symbolic",
            Self::Folder => "folder-open-symbolic",
            Self::Table | Self::Collection => "x-office-spreadsheet-symbolic",
            Self::View | Self::MatView => "view-paged-symbolic",
            Self::Function | Self::Procedure => "system-run-symbolic",
            Self::Sequence => "view-sort-ascending-symbolic",
            Self::Column => "text-x-generic-symbolic",
            Self::KeyColumn => "dialog-password-symbolic",
            Self::Index => "view-list-ordered-symbolic",
            Self::Constraint => "emblem-important-symbolic",
            Self::Trigger => "media-playlist-shuffle-symbolic",
            Self::Key => "text-x-generic-symbolic",
            Self::Topic => "mail-send-receive-symbolic",
            Self::Partition => "view-list-symbolic",
            Self::Placeholder => "content-loading-symbolic",
            Self::Error => "dialog-error-symbolic",
        }
    }

    /// Structural nodes that stay visible while the tree is filtered.
    pub fn is_container(self) -> bool {
        matches!(
            self,
            Self::Connection | Self::Database | Self::Schema | Self::Folder
        )
    }

    /// Table-like objects that can be queried with "Select Top N".
    pub fn is_relation(self) -> bool {
        matches!(
            self,
            Self::Table | Self::View | Self::MatView | Self::Collection
        )
    }
}

/// One entry in the object browser tree.
#[derive(Clone, Debug)]
pub struct Node {
    /// Full path of keys from the root, e.g. `["mydb", "public", "@tables", "users"]`.
    /// A key may differ from the label (folders, encoded `schema␟name`, oids).
    pub path: Vec<String>,
    pub label: String,
    /// Secondary text shown dimmed next to the label (type, size, offsets, ...).
    pub detail: String,
    pub kind: NodeKind,
    /// Whether the node has children (`Driver::browse` is called with its path).
    pub expandable: bool,
}

impl Node {
    /// Node whose key is its label.
    pub fn new(
        parent: &[String],
        label: impl Into<String>,
        kind: NodeKind,
        expandable: bool,
    ) -> Self {
        let label = label.into();
        Self::keyed(parent, label.clone(), label, kind, expandable)
    }

    /// Node with a path key that differs from the shown label.
    pub fn keyed(
        parent: &[String],
        key: impl Into<String>,
        label: impl Into<String>,
        kind: NodeKind,
        expandable: bool,
    ) -> Self {
        let mut path = parent.to_vec();
        path.push(key.into());
        Self {
            path,
            label: label.into(),
            detail: String::new(),
            kind,
            expandable,
        }
    }

    /// Expandable folder node (`key` usually starts with `@`).
    pub fn folder(parent: &[String], key: &str, label: &str) -> Self {
        Self::keyed(parent, key, label, NodeKind::Folder, true)
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    pub fn icon(&self) -> &'static str {
        self.kind.icon()
    }
}

/// Separator used to pack two names into one path key (`schema␟name`).
const KEY_SEP: char = '\u{1f}';

pub fn join_key(a: &str, b: &str) -> String {
    format!("{a}{KEY_SEP}{b}")
}

/// Inverse of [`join_key`]; a key without separator is `("", key)`.
pub fn split_key(key: &str) -> (&str, &str) {
    key.split_once(KEY_SEP).unwrap_or(("", key))
}

/// Kinds of "Script as …" entries in the browser context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptKind {
    Create,
    Select,
    Insert,
    Update,
    Delete,
    Drop,
    Execute,
}

impl ScriptKind {
    pub const ALL: [ScriptKind; 7] = [
        Self::Create,
        Self::Select,
        Self::Insert,
        Self::Update,
        Self::Delete,
        Self::Drop,
        Self::Execute,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Create => "CREATE",
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
            Self::Drop => "DROP",
            Self::Execute => "EXECUTE",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Select => "select",
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Drop => "drop",
            Self::Execute => "execute",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.id() == id)
    }
}

/// One group on a Properties page: key/value rows and/or a table.
#[derive(Clone, Debug, Default)]
pub struct PropSection {
    pub title: String,
    pub rows: Vec<(String, String)>,
    pub table: Option<QueryResult>,
}

impl PropSection {
    pub fn rows(title: &str, rows: Vec<(String, String)>) -> Self {
        Self {
            title: title.into(),
            rows,
            table: None,
        }
    }

    pub fn table(title: &str, table: QueryResult) -> Self {
        Self {
            title: title.into(),
            rows: Vec::new(),
            table: Some(table),
        }
    }
}

/// Column names + one row of values → key/value pairs.
pub fn pairs(columns: &[&str], row: &[String]) -> Vec<(String, String)> {
    columns
        .iter()
        .zip(row)
        .map(|(c, v)| (c.to_string(), v.clone()))
        .collect()
}

/// A tabular result. Everything is rendered as text.
#[derive(Clone, Debug, Default)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// Status line ("12 rows", "OK", "3 statements executed", ...).
    pub message: String,
    /// Set when rows were cut at `row_limit`.
    pub truncated: bool,
}

impl QueryResult {
    pub fn message(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            ..Default::default()
        }
    }

    /// Build a table and cut it at `limit` rows.
    pub fn table(columns: Vec<String>, mut rows: Vec<Vec<String>>, limit: usize) -> Self {
        let total = rows.len();
        let truncated = total > limit;
        rows.truncate(limit);
        let message = if truncated {
            format!("showing {limit} of {total} rows")
        } else {
            format!("{total} rows")
        };
        Self {
            columns,
            rows,
            message,
            truncated,
        }
    }

    /// Two-column key/value table.
    pub fn key_values(pairs: Vec<(String, String)>, limit: usize) -> Self {
        let rows = pairs.into_iter().map(|(k, v)| vec![k, v]).collect();
        Self::table(vec!["key".into(), "value".into()], rows, limit)
    }

    /// Tab separated text (header + rows), used for copy and save.
    pub fn to_tsv(&self) -> String {
        let clean = |s: &str| s.replace(['\t', '\n'], " ");
        let mut out = String::new();
        if !self.columns.is_empty() {
            out.push_str(
                &self
                    .columns
                    .iter()
                    .map(|c| clean(c))
                    .collect::<Vec<_>>()
                    .join("\t"),
            );
            out.push('\n');
        }
        for row in &self.rows {
            out.push_str(&row.iter().map(|c| clean(c)).collect::<Vec<_>>().join("\t"));
            out.push('\n');
        }
        out
    }
}

/// What activating a browser node should run in the Query tab.
#[derive(Clone, Debug)]
pub struct Preview {
    pub database: Option<String>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ActionKind {
    /// Run `command` through the connection's driver (SQL, Redis command, ...).
    #[default]
    Query,
    /// `podman exec <container> sh -c <command>`.
    Exec,
    /// `sh -c <command>` on the host.
    Host,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OutputMode {
    /// Query: result table in the Query tab. Exec/Host: output dialog.
    #[default]
    Show,
    /// Ask for a file and write the output (stdout, or TSV for queries).
    Save,
    /// Only a short notification.
    Toast,
}

/// A maintenance action, either built into a driver or declared in config.toml.
#[derive(Clone, Debug, Deserialize)]
pub struct ActionSpec {
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "type", default)]
    pub kind: ActionKind,
    pub command: String,
    /// Database/context the query runs in (Query kind only). Empty = current one.
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub danger: bool,
    #[serde(default)]
    pub output: OutputMode,
    /// File extension suggested when `output = "save"` (e.g. "sql").
    #[serde(default)]
    pub extension: Option<String>,
    /// `command` as written in config.toml, before `${VAR}` interpolation:
    /// what confirmation dialogs show, so secret values never appear on screen.
    #[serde(skip)]
    pub written_command: String,
}

impl ActionSpec {
    pub fn query(label: &str, description: &str, command: &str) -> Self {
        Self {
            label: label.into(),
            description: description.into(),
            kind: ActionKind::Query,
            command: command.into(),
            database: None,
            danger: false,
            output: OutputMode::Show,
            extension: None,
            written_command: command.into(),
        }
    }

    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    pub fn toast(mut self) -> Self {
        self.output = OutputMode::Toast;
        self
    }

    pub fn in_database(mut self, db: &str) -> Self {
        self.database = Some(db.into());
        self
    }

    /// Names of `{{param}}` placeholders, in order of first appearance.
    pub fn params(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut rest = self.command.as_str();
        while let Some(start) = rest.find("{{") {
            let after = &rest[start + 2..];
            let Some(end) = after.find("}}") else { break };
            let name = after[..end].trim();
            if !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
                && !out.iter().any(|n| n == name)
            {
                out.push(name.to_string());
            }
            rest = &after[end + 2..];
        }
        out
    }

    /// Replace `{{param}}` placeholders with the given values.
    pub fn fill(&self, values: &[(String, String)]) -> String {
        let mut cmd = self.command.clone();
        for (name, value) in values {
            cmd = cmd.replace(&format!("{{{{{name}}}}}"), value);
            cmd = cmd.replace(&format!("{{{{ {name} }}}}"), value);
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_are_found_once_in_order() {
        let a = ActionSpec::query("x", "", r#"{"compact":"{{coll}}"} {{ db }} {{coll}}"#);
        assert_eq!(a.params(), vec!["coll", "db"]);
        let filled = a.fill(&[("coll".into(), "users".into()), ("db".into(), "app".into())]);
        assert_eq!(filled, r#"{"compact":"users"} app users"#);
    }

    #[test]
    fn json_braces_are_not_params() {
        let a = ActionSpec::query("x", "", r#"{"dbStats": {"scale": 1}}"#);
        assert!(a.params().is_empty());
    }

    #[test]
    fn keys_roundtrip() {
        let k = join_key("dbo", "my.table");
        assert_eq!(split_key(&k), ("dbo", "my.table"));
        assert_eq!(split_key("plain"), ("", "plain"));
    }

    #[test]
    fn node_paths_use_keys() {
        let n = Node::folder(&["db".into()], "@tables", "Tables");
        assert_eq!(n.path, ["db", "@tables"]);
        assert_eq!(n.label, "Tables");
        assert!(n.kind.is_container() && n.expandable);
        let t = Node::new(&n.path, "users", NodeKind::Table, true);
        assert_eq!(t.path, ["db", "@tables", "users"]);
        assert!(t.kind.is_relation() && !t.kind.is_container());
    }

    #[test]
    fn script_ids_roundtrip() {
        for k in ScriptKind::ALL {
            assert_eq!(ScriptKind::from_id(k.id()), Some(k));
        }
    }

    #[test]
    fn table_truncates() {
        let rows = (0..10).map(|i| vec![i.to_string()]).collect();
        let r = QueryResult::table(vec!["n".into()], rows, 3);
        assert_eq!(r.rows.len(), 3);
        assert!(r.truncated);
    }
}
