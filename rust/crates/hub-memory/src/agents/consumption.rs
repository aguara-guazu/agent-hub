//! What each session used of the models.

use hub_store::Transaction;

use crate::error::Result;

/// The programs whose own files tell what they used.
const PROGRAMS: [&str; 3] = ["claude_code", "codex_cli", "kiro"];

/// Remembers which session of a program is which session of the chat. A name without a file of its
/// own does not serve.
pub(super) fn link(
    sql: &Transaction<'_>,
    session: &str,
    cli: &str,
    native: &str,
    source: &str,
) -> Result<()> {
    if !PROGRAMS.contains(&cli) || native.is_empty() || native.starts_with("tui:") {
        return Ok(());
    }
    sql.query(
        "INSERT INTO usage_session_links(hub_session_id,cli_kind,native_session_id,source) \
         VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        &[session.into(), cli.into(), native.into(), source.into()],
    )?;
    Ok(())
}

/// The links of the sessions that are older than their table.
pub(super) fn backfill(sql: &Transaction<'_>) -> Result<()> {
    for query in [
        "INSERT INTO usage_session_links(hub_session_id,cli_kind,native_session_id,source) SELECT \
         id,cli_kind,native_id,'hook' FROM chat_sessions WHERE cli_kind IN \
         ('claude_code','codex_cli','kiro') AND native_id IS NOT NULL AND native_id<>'' AND \
         native_id NOT LIKE 'tui:%' ON CONFLICT DO NOTHING",
        "INSERT INTO usage_session_links(hub_session_id,cli_kind,native_session_id,source) SELECT \
         m.session_id,s.cli_kind,m.runtime->>'native_id','fleet_runtime' FROM chat_team_members m \
         JOIN chat_sessions s ON s.id=m.session_id WHERE s.cli_kind IN \
         ('claude_code','codex_cli','kiro') AND m.runtime->>'native_id' IS NOT NULL AND \
         m.runtime->>'native_id'<>'' AND m.runtime->>'native_id' NOT LIKE 'tui:%' ON CONFLICT DO \
         NOTHING",
    ] {
        sql.query(query, &[])?;
    }
    Ok(())
}
