//! The policy of a delegated repository, as the delegation version in force fixed it.

use hub_js::JsValue;
use hub_store::Transaction;

use super::automation::REPOSITORY;
use crate::data::string;
use crate::error::Result;
use crate::sql::{one, text};

/// The push executor never reads limits from the approved item.
#[derive(Clone, Debug)]
pub struct DelegatedPushPolicy {
    pub project_id: String,
    pub repo_id: String,
    pub repo_path: String,
    pub canonical_remote_url: String,
    pub default_branch: String,
    pub allowed_branches: Vec<String>,
    pub remote_name: String,
}

fn list(value: Option<&JsValue>) -> Option<&[JsValue]> {
    match value {
        Some(JsValue::Array(items)) => Some(items),
        _ => None,
    }
}

/// `None` unless the automation is on, the version is not revoked, `git_push` is delegated and the
/// repository is part of the version, so a replaced delegation stops pushes already approved.
pub fn delegated_push_policy(
    sql: &Transaction<'_>,
    repository: &str,
) -> Result<Option<DelegatedPushPolicy>> {
    let row = one(
        sql,
        "SELECT r.project_id,d.document FROM project_repositories r JOIN project_automation a ON \
         a.project_id=r.project_id AND a.enabled=1 JOIN project_delegations d ON \
         d.project_id=a.project_id AND d.version=a.delegation_version AND d.revoked_at IS NULL \
         WHERE r.id=$1",
        &[repository.into()],
    )?;
    let Some(row) = row else {
        return Ok(None);
    };
    let Some(document) = row.json("document")? else {
        return Ok(None);
    };
    let (Some(kinds), Some(repositories)) = (
        list(document.get("item_kinds")),
        list(document.get("repositories")),
    ) else {
        return Ok(None);
    };
    let valid = |entry: &JsValue| REPOSITORY.parse(Some(&entry.to_serde())).is_ok();
    let readable = kinds.iter().all(|kind| matches!(kind, JsValue::String(_)))
        && repositories.iter().all(valid);
    let pushes = kinds
        .iter()
        .any(|kind| string(Some(kind)).as_deref() == Some("git_push"));
    let field = |entry: &JsValue, name: &str| string(entry.get(name)).unwrap_or_default();
    let found = repositories
        .iter()
        .find(|entry| field(entry, "repo_id") == repository);
    let Some(found) = found.filter(|_| readable && pushes) else {
        return Ok(None);
    };
    let branches = list(found.get("allowed_branches")).unwrap_or_default();
    Ok(Some(DelegatedPushPolicy {
        project_id: text(&row, "project_id"),
        repo_id: repository.to_owned(),
        repo_path: field(found, "repo_path"),
        canonical_remote_url: field(found, "canonical_remote_url"),
        default_branch: field(found, "default_branch"),
        allowed_branches: branches
            .iter()
            .filter_map(|one| string(Some(one)))
            .collect(),
        remote_name: field(found, "remote_name"),
    }))
}
