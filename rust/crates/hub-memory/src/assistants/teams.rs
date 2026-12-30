//! Which projects have an assistant that may form teams.

use hub_contracts::ContractError;
use hub_store::Transaction;

use super::context::history_allows_remote;
use crate::agents::teams::runtime::Residents;
use crate::error::Result;
use crate::sql::exists;

const PAUSED: &str = "El asistente de este proyecto está pausado.";
const REMOTE_OFF: &str =
    "El procesamiento remoto está desactivado. Los agentes de la flota usan proveedores externos.";
const LOCAL_SOURCES: &str = "Este proyecto contiene fuentes de procesamiento local. Los trabajadores de la flota tienen acceso al proyecto completo. El asistente puede continuar el análisis con las fuentes autorizadas para este turno.";

fn require(allowed: bool, message: &'static str) -> Result<()> {
    if allowed {
        Ok(())
    } else {
        Err(ContractError::new(409, message).into())
    }
}

pub fn require_resident_project(
    sql: &Transaction<'_>,
    project: &str,
    delegates: bool,
) -> Result<()> {
    let active = "SELECT 1 FROM assistant_profiles p JOIN entities e ON e.id=p.project_id
    WHERE p.project_id=$1 AND e.kind='project' AND p.config->>'active'=1 AND e.data->>'merged_into' IS NULL
    AND e.data->>'memory_state' IS NOT 'archived' AND coalesce(e.data->>'homebrew',0) NOT IN (1,'true')
    AND e.id NOT IN (SELECT project_id FROM archived_projects)";
    require(exists(sql, active, &[project.into()])?, PAUSED)?;
    if delegates {
        let remote =
            "SELECT 1 FROM settings WHERE key='ai' AND value->>'remote_processing_enabled'=1";
        require(exists(sql, remote, &[])?, REMOTE_OFF)?;
        require(history_allows_remote(sql, project)?, LOCAL_SOURCES)?;
    }
    Ok(())
}

pub struct AssistantResidents;

impl Residents for AssistantResidents {
    fn check(&self, sql: &Transaction<'_>, project: &str, delegates: bool) -> Result<()> {
        require_resident_project(sql, project, delegates)
    }
}
