//! `sharing/processing.ts`: the people of a project split the extraction of its sources.
//! The claims are advisory; the identity of a publication makes a double attempt harmless.

use std::path::Path;

use hub_js::JsValue;
use hub_net::digest;

use crate::ai::AiConfig;
use crate::data::{js, object, truthy};
use crate::error::Result;
use crate::sharing::policy::field;
use crate::sharing::projects::Book;
use crate::sharing::{Claim, Turn};
use crate::sql::{exists, text};

const PIPELINE: &str = "memory-extraction-v1";

impl Book<'_, '_> {
    /// Who is to take the facts of `version`. Other hubs compute the same claim keys.
    pub fn turn(&self, directory: &Path, version: &str, config: &AiConfig) -> Result<Turn> {
        let rows = self.sql.query(
            "SELECT i.project_id,i.item_key,s.entity_id FROM shared_items i JOIN sources s ON \
             s.entity_id=i.entity_id
             WHERE s.current_version_id=$1",
            &[version.into()],
        )?;
        let mut claims = Vec::new();
        if rows.is_empty() || config.extraction == "disabled" {
            return Ok(Turn::Ours(claims));
        }
        for row in &rows {
            let (project, entity) = (text(row, "project_id"), text(row, "entity_id"));
            if self.member(&project, true).is_err() {
                return Ok(Turn::Done);
            }
            let source = self.source(directory, &project, &entity, None, None)?;
            let key = digest(&object([
                ("project", js(project.as_str())),
                ("resource", js(text(row, "item_key"))),
                ("fragments", field(&source, "fragments").clone()),
                ("pipeline", js(PIPELINE)),
                ("provider", js(config.extraction.as_str())),
                ("model", js(config.extraction_model.as_str())),
                ("reasoning", js(config.extraction_reasoning_effort.as_str())),
            ]));
            let done = exists(
                self.sql,
                "SELECT id FROM shared_events WHERE project_id=$1 AND \
                 payload->>'kind'='publication' AND payload->>'processing_key'=$2 LIMIT 1",
                &[project.as_str().into(), key.as_str().into()],
            )?;
            if done {
                return Ok(Turn::Done);
            }
            let claim = self.claim(&project, &key, None)?;
            if !truthy(claim.get("claimed")) {
                return Ok(Turn::Theirs);
            }
            claims.push(Claim {
                project,
                key,
                entity,
            });
        }
        Ok(Turn::Ours(claims))
    }

    /// Marks the source with the key of its extraction and publishes it.
    pub fn publish_extraction(&self, directory: &Path, claim: &Claim) -> Result<JsValue> {
        self.sql.query(
            "UPDATE entities SET data=json_set(data,'$.shared_processing_key',$2) WHERE id=$1",
            &[claim.entity.as_str().into(), claim.key.as_str().into()],
        )?;
        self.publish(directory, &claim.project, &claim.entity, None, None, None)
    }
}
