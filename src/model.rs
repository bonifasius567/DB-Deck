//! Shared data types passed between drivers and the UI.

use serde::Deserialize;

/// One entry in the object browser tree.
#[derive(Clone, Debug)]
pub struct Node {
    /// Full path from the root, e.g. `["mydb", "public", "users"]`.
    pub path: Vec<String>,
    pub label: String,
    /// Secondary text shown dimmed next to the label (type, size, offsets, ...).
    pub detail: String,
    pub icon: &'static str,
    /// Whether the node has children (`Driver::browse` is called with its path).
    pub expandable: bool,
}

impl Node {
    pub fn new(
        parent: &[String],
        label: impl Into<String>,
        icon: &'static str,
        expandable: bool,
    ) -> Self {
        let label = label.into();
        let mut path = parent.to_vec();
        path.push(label.clone());
        Self {
            path,
            label,
            detail: String::new(),
            icon,
            expandable,
        }
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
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
            format!("{limit} dari {total} baris ditampilkan")
        } else {
            format!("{total} baris")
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
    fn table_truncates() {
        let rows = (0..10).map(|i| vec![i.to_string()]).collect();
        let r = QueryResult::table(vec!["n".into()], rows, 3);
        assert_eq!(r.rows.len(), 3);
        assert!(r.truncated);
    }
}
