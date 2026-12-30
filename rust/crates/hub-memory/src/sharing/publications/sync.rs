//! The pass that publishes the sources that changed.

use super::*;

const SOURCE_RETRY_MS: i64 = 60_000;
const UNPREPARED: &str = "No se pudo preparar esta fuente para compartir";

/// What a pass over the sources of the shared projects did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Synced {
    pub published: u64,
    /// Instant of the next source that failed and is to be tried again.
    pub retry_at: Option<i64>,
}

impl Book<'_, '_> {
    pub(super) fn checkpoint(
        &self,
        project: &str,
        entity: &str,
        key: &str,
        fingerprint: &str,
        heads: JsValue,
    ) -> Result<()> {
        self.sql.query(
            "INSERT INTO shared_source_sync(project_id,entity_id,item_key,input_hash,heads) \
             VALUES($1,$2,$3,$4,$5)
             ON CONFLICT(project_id,entity_id) DO UPDATE SET item_key=excluded.item_key,\
             input_hash=excluded.input_hash,heads=excluded.heads,checked_at=now(),error=NULL,\
             next_retry_at=NULL",
            &[
                project.into(),
                entity.into(),
                key.into(),
                fingerprint.into(),
                stored(heads),
            ],
        )?;
        Ok(())
    }

    /// Sources of the project that are not shared yet, or failed.
    pub fn pending_sources(&self, project: &str) -> Result<JsValue> {
        let rows = self.sql.query(
            "SELECT e.id,e.title,c.error,c.checked_at,c.next_retry_at FROM sources s JOIN \
             entities e ON e.id=s.entity_id
             JOIN links l ON l.from_id=e.id AND l.type='project' AND l.to_id=$1
             LEFT JOIN shared_source_sync c ON c.project_id=$1 AND c.entity_id=e.id
             WHERE c.input_hash IS NULL OR c.error IS NOT NULL ORDER BY e.title LIMIT 100",
            &[project.into()],
        )?;
        crate::sql::jsons(&rows)
    }

    /// Publishes a source when its local form changed since the last pass.
    fn sync_source(&self, directory: &Path, project: &str, entity: &str) -> Result<bool> {
        self.member(project, true)?;
        let previous = one(
            self.sql,
            "SELECT * FROM shared_source_sync WHERE project_id=$1 AND entity_id=$2",
            &[project.into(), entity.into()],
        )?;
        let key = previous.as_ref().and_then(|row| row.text("item_key"));
        let payload = self.source(directory, project, entity, key, None)?;
        let fingerprint = input_hash(&payload);
        let heads = previous.as_ref().map(|row| row.json("heads")).transpose()?;
        let heads = heads.flatten().cloned();
        let unchanged = previous
            .as_ref()
            .is_some_and(|row| row.text("input_hash") == Some(&fingerprint));
        let item = text_of(&payload, "key");
        let result = match unchanged {
            true => None,
            false => {
                let replaced = heads.clone().unwrap_or_else(|| JsValue::Array(Vec::new()));
                let done = self.publish(
                    directory,
                    project,
                    entity,
                    Some(&item),
                    None,
                    Some(replaced),
                )?;
                Some(done)
            }
        };
        let now = match &result {
            Some(result) => strings([text_of(result, "event_id")]),
            None => heads.unwrap_or_else(|| field(&payload, "previous").clone()),
        };
        self.checkpoint(project, entity, &item, &fingerprint, now)?;
        Ok(result.is_some_and(|result| !truthy(result.get("duplicate"))))
    }
}

/// Scans every source of the enabled shared projects, or of one, in batches of `limit`, and
/// publishes those that changed. A source that fails does not keep the others from being shared.
pub async fn sync_sources(store: &Store, project: Option<&str>, limit: usize) -> Result<Synced> {
    let only = project.map(str::to_owned);
    let projects = store
        .read(move |sql| {
            let rows = sql.query(
                "SELECT id FROM shared_projects WHERE enabled=1 AND ($1 IS NULL OR id=$1) ORDER \
                 BY id",
                &[only.into()],
            )?;
            Ok(texts(&rows, "id"))
        })
        .await?;
    let mut synced = Synced::default();
    for project in projects {
        let id = project.clone();
        let member = in_transaction(store, move |book| book.member(&id, true).map(|_| ()));
        match member.await {
            Ok(()) => {}
            Err(Error::Refused(error)) if [403, 409].contains(&error.status) => continue,
            Err(error) => return Err(error),
        }
        let mut cursor = String::new();
        loop {
            let (id, after) = (project.clone(), cursor.clone());
            let batch = store
                .read(move |sql| {
                    let rows = sql.query(
                        "SELECT s.entity_id FROM sources s JOIN links l ON l.from_id=s.entity_id \
                         AND l.type='project' AND l.to_id=$1
                         LEFT JOIN shared_source_sync c ON c.project_id=$1 AND \
                         c.entity_id=s.entity_id
                         WHERE s.current_version_id IS NOT NULL AND s.entity_id>$3
                         AND (c.next_retry_at IS NULL OR c.next_retry_at<=now())
                         ORDER BY s.entity_id LIMIT $2",
                        &[
                            id.into(),
                            Param::Integer(i64::try_from(limit).unwrap_or(i64::MAX)),
                            after.into(),
                        ],
                    )?;
                    Ok(texts(&rows, "entity_id"))
                })
                .await?;
            let Some(last) = batch.last() else {
                break;
            };
            cursor.clone_from(last);
            let full = batch.len() >= limit;
            for entity in batch {
                let (id, source) = (project.clone(), entity.clone());
                let done = with_originals(store, move |book, directory| {
                    book.sync_source(directory, &id, &source)
                })
                .await;
                match done {
                    Ok(published) => synced.published += u64::from(published),
                    Err(error) => failed(store, &project, entity, error).await?,
                }
            }
            if !full {
                break;
            }
        }
        let id = project.clone();
        let next = store
            .read(move |sql| {
                let row = one(
                    sql,
                    "SELECT MIN(c.next_retry_at) AS at FROM shared_source_sync c
                     JOIN sources s ON s.entity_id=c.entity_id
                     JOIN links l ON l.from_id=s.entity_id AND l.type='project' AND \
                     l.to_id=c.project_id
                     WHERE c.project_id=$1 AND c.next_retry_at IS NOT NULL AND \
                     s.current_version_id IS NOT NULL",
                    &[id.into()],
                )?;
                Ok(row.and_then(|row| row.text("at").and_then(parse_date)))
            })
            .await?;
        if let Some(at) = next {
            synced.retry_at = Some(synced.retry_at.map_or(at, |known| known.min(at)));
        }
    }
    Ok(synced)
}

/// Records why a source could not be shared and when to try it again.
async fn failed(store: &Store, project: &str, entity: String, error: Error) -> Result<()> {
    let message = match error {
        Error::Refused(error) => error.message,
        Error::Store(_) => UNPREPARED.to_owned(),
    };
    let retry = store.context.clock.now_ms().saturating_add(SOURCE_RETRY_MS);
    let retry = iso_string(retry).unwrap_or_default();
    let project = project.to_owned();
    crate::sql::write(&store.context.db, move |sql| {
        sql.query(
            "INSERT INTO shared_source_sync(project_id,entity_id,error,next_retry_at) \
             VALUES($1,$2,$3,$4)
             ON CONFLICT(project_id,entity_id) DO UPDATE SET checked_at=now(),\
             error=excluded.error,next_retry_at=excluded.next_retry_at",
            &[project.into(), entity.into(), message.into(), retry.into()],
        )?;
        Ok(())
    })
    .await
}
