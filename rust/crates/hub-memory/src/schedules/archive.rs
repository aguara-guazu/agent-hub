//! What the archive of a project changes in the runs of the scheduler.

use hub_store::Transaction;

use super::store::RunRow;
use crate::error::Result;
use crate::sql::{exists, one, text};

/// The version of every project that was ever archived.
pub fn revision(sql: &Transaction<'_>) -> Result<String> {
    let row = one(
        sql,
        "SELECT coalesce(group_concat(project_id||':'||version,',' ORDER BY project_id),'') AS \
         revision FROM project_archive_state",
        &[],
    )?;
    Ok(row.map(|row| text(&row, "revision")).unwrap_or_default())
}

/// The part of a revision that concerns `projects`; all of it without a list.
pub fn scoped_revision(revision: &str, projects: Option<&[String]>) -> String {
    let Some(projects) = projects else {
        return revision.to_owned();
    };
    let kept = revision.split(',').filter(|entry| {
        let project = entry.split(':').next().unwrap_or_default();
        projects.iter().any(|known| known == project)
    });
    kept.collect::<Vec<_>>().join(",")
}

/// Whether the run gathers several projects.
pub fn aggregate(run: &RunRow) -> bool {
    let template = run.defined("template");
    matches!(template.as_deref(), Some("daily_brief" | "daily_close"))
}

/// Whether the project of the run is archived, or was resumed after the occurrence.
pub fn archived_occurrence(sql: &Transaction<'_>, run: &RunRow) -> Result<bool> {
    let Some(project) = run.defined("project_id").filter(|id| !id.is_empty()) else {
        return Ok(false);
    };
    exists(
        sql,
        "SELECT 1 FROM project_archive_state WHERE project_id=$1 AND (archived_at IS NOT NULL OR \
         resumed_at>$2)",
        &[project.into(), run.scheduled_for.as_str().into()],
    )
}
