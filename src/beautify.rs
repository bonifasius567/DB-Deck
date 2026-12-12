//! Query-editor text tools: Beautify and Toggle Comment. Pure functions over
//! text; the Query tab applies them to the selection or the whole editor.

use anyhow::{Context, Result, bail};
use sqlformat::{Dialect, FormatOptions, Indent, QueryParams};

use crate::completion::Syntax;

/// Whether [`beautify`] does anything for this language.
pub fn can_beautify(syntax: Syntax) -> bool {
    syntax.is_sql() || syntax == Syntax::Mongo
}

/// Reformat `text`: SQL with keywords in upper case and one clause per line,
/// MongoDB commands as indented JSON.
pub fn beautify(syntax: Syntax, text: &str) -> Result<String> {
    match syntax {
        Syntax::Mongo => {
            let json: serde_json::Value =
                serde_json::from_str(text.trim()).context("not valid JSON")?;
            Ok(serde_json::to_string_pretty(&json)?)
        }
        Syntax::TSql => {
            // `GO` is a client batch separator, not SQL: format each batch on its own.
            let batches: Vec<String> = split_go(text)
                .iter()
                .filter(|b| !b.trim().is_empty())
                .map(|b| fix_top(&format_sql(b, Dialect::SQLServer)))
                .collect();
            Ok(batches.join("\nGO\n\n"))
        }
        Syntax::Postgres => Ok(format_sql(text, Dialect::PostgreSql)),
        Syntax::MySql | Syntax::Sqlite => Ok(format_sql(text, Dialect::Generic)),
        _ => bail!("there is no beautifier for this language"),
    }
}

fn format_sql(text: &str, dialect: Dialect) -> String {
    let options = FormatOptions {
        indent: Indent::Spaces(4),
        uppercase: Some(true),
        lines_between_queries: 2,
        max_inline_arguments: Some(60),
        dialect,
        ..FormatOptions::default()
    };
    sqlformat::format(text.trim(), &QueryParams::None, &options)
}

/// The formatter does not know T-SQL's `TOP`: it leaves `top (n)` in front of
/// the first column. Put it back on the SELECT line, upper case.
fn fix_top(sql: &str) -> String {
    let lines: Vec<&str> = sql.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let select = matches!(line.trim(), "SELECT" | "SELECT DISTINCT");
        let next = lines.get(i + 1).map(|l| l.trim_start()).unwrap_or_default();
        if select && next.len() > 4 && next[..4].eq_ignore_ascii_case("top ") {
            let rest = next[4..].trim_start();
            // `(n)` or `n`, optionally followed by PERCENT / WITH TIES.
            let count_len = if rest.starts_with('(') {
                rest.find(')').map_or(rest.len(), |p| p + 1)
            } else {
                rest.find(char::is_whitespace).unwrap_or(rest.len())
            };
            let mut top = format!("TOP {}", &rest[..count_len]);
            let mut after = rest[count_len..].trim_start();
            for word in ["percent", "with ties"] {
                if after.len() >= word.len() && after[..word.len()].eq_ignore_ascii_case(word) {
                    top.push(' ');
                    top.push_str(&word.to_uppercase());
                    after = after[word.len()..].trim_start();
                }
            }
            let indent = &lines[i + 1][..lines[i + 1].len() - next.len()];
            i += 2;
            // `WITH TIES` was split off as if it started a CTE.
            let mut after = after.to_string();
            if after.is_empty()
                && lines.get(i).map(|l| l.trim()) == Some("WITH")
                && let Some(l) = lines.get(i + 1)
                && l.len() >= 4
                && l[..4].eq_ignore_ascii_case("ties")
            {
                top.push_str(" WITH TIES");
                after = l[4..].trim_start().to_string();
                i += 2;
            }
            out.push(format!("{line} {top}"));
            if !after.is_empty() {
                out.push(format!("{indent}{after}"));
            }
            continue;
        }
        out.push(line.to_string());
        i += 1;
    }
    out.join("\n")
}

/// Split T-SQL on lines that hold only `GO`.
fn split_go(text: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for line in text.lines() {
        if line.trim().eq_ignore_ascii_case("go") {
            out.push(String::new());
        } else {
            let cur = out.last_mut().expect("never empty");
            cur.push_str(line);
            cur.push('\n');
        }
    }
    out
}

/// Line-comment marker of a language, if it has one.
pub fn comment_prefix(syntax: Syntax) -> Option<&'static str> {
    syntax.is_sql().then_some("--")
}

/// Comment out every non-blank line, or uncomment them when all already are.
pub fn toggle_comment(text: &str, prefix: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let all_commented = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .all(|l| l.trim_start().starts_with(prefix));
    lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                return l.to_string();
            }
            let indent = &l[..l.len() - l.trim_start().len()];
            let rest = l.trim_start();
            if all_commented {
                let rest = &rest[prefix.len()..];
                format!("{indent}{}", rest.strip_prefix(' ').unwrap_or(rest))
            } else {
                format!("{indent}{prefix} {rest}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_is_beautified_per_dialect() {
        let s = beautify(
            Syntax::Postgres,
            "select id, name from public.users u join orders o on o.user_id = u.id where u.id = 1",
        )
        .unwrap();
        assert!(s.starts_with("SELECT"), "{s}");
        assert!(s.contains("\nFROM\n") && s.contains("\nWHERE\n"), "{s}");
        let my = beautify(Syntax::MySql, "select `order`.id from `order`").unwrap();
        assert!(my.contains("`order`.id"), "{my}");
        let ms = beautify(Syntax::TSql, "select [Order Id] from dbo.[Orders]\ngo\nselect 1").unwrap();
        assert!(ms.contains("[Order Id]") && ms.contains("\nGO\n"), "{ms}");
        let top = beautify(Syntax::TSql, "select top (500) * from dbo.t").unwrap();
        assert!(top.starts_with("SELECT TOP (500)\n    *\nFROM"), "{top}");
        let ties = beautify(Syntax::TSql, "select top 5 with ties a, b from t order by a").unwrap();
        assert!(ties.starts_with("SELECT TOP 5 WITH TIES\n    a,"), "{ties}");
    }

    #[test]
    fn mongo_json_is_indented() {
        let s = beautify(Syntax::Mongo, r#"{"find":"items","filter":{"a":1}}"#).unwrap();
        assert_eq!(s.lines().count(), 6, "{s}");
        assert!(beautify(Syntax::Mongo, "{nope").is_err());
        assert!(beautify(Syntax::Redis, "GET x").is_err());
    }

    #[test]
    fn comments_toggle() {
        let on = toggle_comment("SELECT 1\n\n  FROM t", "--");
        assert_eq!(on, "-- SELECT 1\n\n  -- FROM t");
        assert_eq!(toggle_comment(&on, "--"), "SELECT 1\n\n  FROM t");
        // Mixed lines are all commented first.
        assert_eq!(toggle_comment("-- a\nb", "--"), "-- -- a\n-- b");
    }
}
