//! `parseFrontmatter` of `packages/shared/src/skill-files.ts`.

use std::sync::LazyLock;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::js;

#[derive(Debug, PartialEq, Serialize)]
pub struct Frontmatter {
    pub fields: Map<String, Value>,
    pub body: String,
}

struct Patterns {
    block: regress::Regex,
    line_break: regress::Regex,
    key: regress::Regex,
    scalar_block: regress::Regex,
}

static PATTERNS: LazyLock<Option<Patterns>> = LazyLock::new(|| {
    Some(Patterns {
        block: regress::Regex::new(r"^---\r?\n([\s\S]*?)\r?\n---[ \t]*(?:\r?\n|$)").ok()?,
        line_break: regress::Regex::new(r"\r?\n").ok()?,
        key: regress::Regex::new(r"^([A-Za-z0-9_-]+):(.*)$").ok()?,
        scalar_block: regress::Regex::new(r"^([>|])([+-]?)$").ok()?,
    })
});

fn unquote(raw: &str) -> String {
    let value = js::trim(raw);
    let inner = |quote: char| {
        value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
    };
    if let Some(inner) = inner('"') {
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if let Some(inner) = inner('\'') {
        return inner.replace("''", "'");
    }
    value.to_owned()
}

fn indented(line: &str) -> bool {
    line.starts_with(js::is_space) && !js::trim(line).is_empty()
}

fn collapse_spaces(text: &str) -> String {
    text.split(js::is_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Reads only what skill metadata needs: plain or quoted scalars, `>` and `|` blocks and indented continuations.
/// Without a frontmatter block `fields` is empty and `body` is the whole text.
pub fn parse_frontmatter(raw: &str) -> Frontmatter {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let plain = || Frontmatter {
        fields: Map::new(),
        body: text.to_owned(),
    };
    let Some(patterns) = PATTERNS.as_ref() else {
        return plain();
    };
    let Some(found) = patterns.block.find(text) else {
        return plain();
    };
    let Some(header) = found.group(1).and_then(|range| text.get(range)) else {
        return plain();
    };

    let mut lines = Vec::new();
    let mut start = 0;
    for separator in patterns.line_break.find_iter(header) {
        lines.push(header.get(start..separator.start()).unwrap_or_default());
        start = separator.end();
    }
    lines.push(header.get(start..).unwrap_or_default());

    let mut fields = Map::new();
    let mut index = 0;
    while let Some(line) = lines.get(index) {
        let Some(matched) = patterns.key.find(line) else {
            index += 1;
            continue;
        };
        let group = |n: usize| {
            matched
                .group(n)
                .and_then(|range| line.get(range))
                .unwrap_or_default()
        };
        let key = group(1);
        let rest = js::trim(group(2));
        let mut continuation = Vec::new();
        let mut next = index + 1;
        while let Some(candidate) = lines
            .get(next)
            .filter(|line| indented(line) || js::trim(line).is_empty())
        {
            if js::trim(candidate).is_empty()
                && !lines.get(next + 1).is_some_and(|line| indented(line))
            {
                break;
            }
            continuation.push(*candidate);
            next += 1;
        }
        let value = if let Some(block) = patterns.scalar_block.find(rest) {
            let dedented = continuation
                .iter()
                .map(|line| line.trim_start_matches(js::is_space));
            if block.group(1).and_then(|range| rest.get(range)) == Some(">") {
                collapse_spaces(&dedented.collect::<Vec<_>>().join(" "))
            } else {
                js::trim(&dedented.collect::<Vec<_>>().join("\n")).to_owned()
            }
        } else if !continuation.is_empty() && !rest.is_empty() && !rest.starts_with(['"', '\'']) {
            let joined = std::iter::once(rest)
                .chain(continuation.iter().map(|line| js::trim(line)))
                .collect::<Vec<_>>()
                .join(" ");
            js::trim(&joined).to_owned()
        } else {
            unquote(rest)
        };
        fields.insert(key.to_owned(), Value::String(value));
        index = next;
    }
    Frontmatter {
        fields,
        body: text.get(found.end()..).unwrap_or_default().to_owned(),
    }
}
