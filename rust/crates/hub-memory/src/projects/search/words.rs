//! What a person writes in a search box, as conditions of the text indexes.

use std::sync::LazyLock;

use hub_store::Param;
use regress::Regex;

/// Words and quoted phrases, each with its minus sign.
static PARTS: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::with_flags(r#"(-?)"([^"]*)"|(-?)([^\s"]+)"#, "u").ok());
static TOKENS: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::with_flags(r"[\p{L}\p{N}_]+", "u").ok());

pub struct Matches {
    /// Selects `rid` and `rank`.
    pub sql: String,
    /// The person excluded something or gave alternatives, so a literal match says nothing.
    pub operators: bool,
}

#[derive(Default)]
struct Clause {
    positive: Vec<String>,
    negative: Vec<String>,
}

/// `$n` of a parameter that is added to `params`.
pub fn bind(params: &mut Vec<Param>, value: impl Into<Param>) -> String {
    params.push(value.into());
    format!("${}", params.len())
}

/// Every word, but for those with a minus sign; `or` separates alternatives. `table` is `fragments`
/// or `entities`.
pub fn matches(table: &str, text: &str, params: &mut Vec<Param>) -> Matches {
    let mut clauses = vec![Clause::default()];
    let (mut alternative, mut operators) = (false, false);
    for part in PARTS.iter().flat_map(|parts| parts.find_iter(text)) {
        let group = |at: usize| part.group(at).map(|range| &text[range]);
        let quoted = group(2).is_some();
        let raw = group(2).or(group(4)).unwrap_or_default();
        let negative = [1, 3].into_iter().any(|at| group(at) == Some("-"));
        let started = clauses
            .last()
            .is_some_and(|last| !last.positive.is_empty() || !last.negative.is_empty());
        if !quoted && !negative && raw.eq_ignore_ascii_case("or") {
            alternative = started;
            continue;
        }
        let tokens = TOKENS.iter().flat_map(|tokens| tokens.find_iter(raw));
        let tokens: Vec<&str> = tokens.map(|token| &raw[token.range()]).collect();
        if tokens.is_empty() {
            continue;
        }
        if alternative {
            clauses.push(Clause::default());
            (alternative, operators) = (false, true);
        }
        operators |= negative;
        let Some(clause) = clauses.last_mut() else {
            continue;
        };
        let words = tokens.iter().map(|token| format!("\"{token}\""));
        let phrase = || format!("\"{}\"", tokens.join(" "));
        match (negative, quoted) {
            (true, true) => clause.negative.push(phrase()),
            (false, true) => clause.positive.push(phrase()),
            (true, false) => {
                let words = words.collect::<Vec<_>>().join(" AND ");
                clause.negative.push(format!("({words})"));
            }
            (false, false) => clause.positive.extend(words),
        }
    }

    // The index has no way to say only what is excluded, so that part goes by row ids.
    let index = format!("{table}_fts");
    let mut branches = Vec::new();
    for Clause { positive, negative } in clauses {
        let excluded = (!negative.is_empty()).then(|| {
            let words = bind(params, negative.join(" OR "));
            format!("NOT IN (SELECT rowid FROM {index} WHERE {index} MATCH {words})")
        });
        if positive.is_empty() {
            branches.extend(
                excluded.map(|excluded| {
                    format!("SELECT rid,0 AS rank FROM {table} WHERE rid {excluded}")
                }),
            );
            continue;
        }
        let words = bind(params, positive.join(" AND "));
        let excluded = excluded.map(|excluded| format!(" AND rowid {excluded}"));
        branches.push(format!(
            "SELECT rowid AS rid,-bm25({index}) AS rank FROM {index} WHERE {index} MATCH \
             {words}{}",
            excluded.unwrap_or_default()
        ));
    }
    let sql = match branches.as_slice() {
        [] => "SELECT NULL AS rid,0 AS rank WHERE 0".to_owned(),
        [branch] => branch.clone(),
        _ => format!(
            "WITH matches AS MATERIALIZED ({}) SELECT rid,max(rank) AS rank FROM matches GROUP BY \
             rid",
            branches.join(" UNION ALL ")
        ),
    };
    Matches { sql, operators }
}

/// The longest literal piece of `text` as a `LIKE` pattern, for the index of three letter pieces.
/// Every row that has the text has the piece too. A shorter one cannot use that index.
pub fn piece(text: &str) -> Option<String> {
    let pattern = format!("%{text}%").to_lowercase();
    let mut pieces = vec![Vec::new()];
    let mut letters = pattern.chars().peekable();
    while let Some(letter) = letters.next() {
        let letter = match letter {
            '\\' => letters.next().unwrap_or('\\'),
            '%' | '_' => {
                pieces.push(Vec::new());
                continue;
            }
            letter => letter,
        };
        if let Some(piece) = pieces.last_mut() {
            piece.push(letter);
        }
    }
    let longest = pieces.into_iter().rev().max_by_key(Vec::len)?;
    let literal: String = longest.iter().collect();
    (longest.len() >= 3).then(|| format!("\"{}\"", literal.replace('"', "\"\"")))
}
