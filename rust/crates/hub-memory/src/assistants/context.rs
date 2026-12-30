//! What the assistant may send to a model.

use std::sync::LazyLock;

use hub_store::Transaction;
use regress::Regex;

use crate::error::Result;
use crate::sql::exists;

const STOPWORDS: &str = "para sobre como esta esto este tiene donde cuando hola favor algo gracias alguna puedo podemos quien ante esto pueden hace somos hace about please with your from this that tiene tengo";
const TERMS: usize = 12;

/// The distinct words of a text worth searching for.
pub fn terms(text: &str) -> Vec<String> {
    static PATTERN: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"[\p{L}\d]+-\d+|[\p{L}\d]{3,}", "gu").ok());
    let lower = text.to_lowercase();
    let mut found: Vec<String> = Vec::new();
    let matches = PATTERN.iter().flat_map(|p| p.find_iter(&lower));
    for word in matches.filter_map(|m| lower.get(m.range())) {
        if !STOPWORDS.split(' ').any(|s| s == word) && !found.iter().any(|w| w == word) {
            found.push(word.to_owned());
        }
    }
    found.truncate(TERMS);
    found
}

/// A conversation can quote older turns, including material whose sharing preference changed.
pub fn history_allows_remote(sql: &Transaction<'_>, project: &str) -> Result<bool> {
    let query = "SELECT 1 WHERE EXISTS(SELECT 1 FROM entities WHERE id=$1 AND data->>'remote_processing' IN (0,'false'))
    OR EXISTS(SELECT 1 FROM entities e JOIN links l ON l.from_id=e.id
    WHERE l.to_id=$1 AND l.type='project' AND (e.data->>'remote_processing' IN (0,'false') OR EXISTS(
      SELECT 1 FROM links d JOIN entities other ON other.id=d.to_id WHERE d.from_id=e.id AND d.type IN ('project','derived_from') AND other.data->>'remote_processing' IN (0,'false'))))
    OR EXISTS(SELECT 1 FROM connectors c,json_each(c.project_ids) p WHERE p.value=$1 AND c.config->>'remote_processing' IN (0,'false'))
    OR EXISTS(SELECT 1 FROM assistant_cases c WHERE c.project_id=$1 AND (c.source->>'remote'=0 OR EXISTS(SELECT 1 FROM json_each(c.evidence) ev WHERE ev.value->>'remote'=0)))
    OR EXISTS(SELECT 1 FROM assistant_messages m,json_each(m.evidence) ev WHERE m.project_id=$1 AND ev.value->>'remote'=0)";
    Ok(!exists(sql, query, &[project.into()])?)
}
