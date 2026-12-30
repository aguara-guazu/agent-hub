//! What was received, written into the local memory as sources and facts.

use super::*;

impl Book<'_, '_> {
    /// The local source that already has these fragments, among those of the same kind.
    fn candidate(&self, project: &str, publication: &JsValue) -> Result<Option<hub_store::Row>> {
        let candidates = self.sql.query(
            "SELECT s.*,e.data FROM sources s JOIN entities e ON e.id=s.entity_id JOIN links l \
             ON l.from_id=e.id AND l.type='project' AND l.to_id=$1
             WHERE e.kind=$2 AND (s.url=$3 OR e.title=$4) LIMIT 200",
            &[
                project.into(),
                text_of(publication, "source_kind").into(),
                param(publication.get("url")),
                text_of(publication, "title").into(),
            ],
        )?;
        let wanted = digest(field(publication, "fragments"));
        for candidate in candidates {
            let local = self.sql.query(
                "SELECT f.text,p.title AS speaker,f.offset_ms FROM fragments f LEFT JOIN \
                 entities p ON p.id=f.speaker_id
                 WHERE f.version_id=$1 ORDER BY f.ordinal",
                &[text(&candidate, "current_version_id").into()],
            )?;
            let normalized = local.iter().map(|row| {
                let mut value = vec![("text".into(), js(text(row, "text")))];
                let speaker = text(row, "speaker");
                if !speaker.is_empty() {
                    value.push(("speaker".into(), js(speaker)));
                }
                if let Some(offset) = row.number("offset_ms") {
                    value.push(("offset_ms".into(), JsValue::Number(offset)));
                }
                JsValue::Object(value)
            });
            if digest(&JsValue::Array(normalized.collect())) == wanted {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }

    /// Brings the latest publication of `key` into the local memory, with its facts; `true` when
    /// it imported a source, which is to be signaled once committed.
    pub fn materialize(&self, directory: &Path, project: &str, key: &str) -> Result<bool> {
        let heads = self.heads(project, key)?;
        let Some((chosen, payload)) = heads.0.first() else {
            return Ok(false);
        };
        let mut publication = payload.clone();
        let versions: HashSet<String> = heads
            .0
            .iter()
            .map(|(_, p)| digest(&version_content(p)))
            .collect();
        if versions.len() == 1 {
            let facts = heads.0.iter().flat_map(|(_, p)| items(p, "facts"));
            publication = with(&publication, "facts", union(facts));
        }
        let mapping = one(
            self.sql,
            "SELECT * FROM shared_items WHERE project_id=$1 AND item_key=$2",
            &[project.into(), key.into()],
        )?;
        let mapped = mapping.as_ref().map(|row| text(row, "entity_id"));
        let mut existing = match mapped.filter(|id| !id.is_empty()) {
            Some(entity) => one(
                self.sql,
                "SELECT s.*,e.data FROM sources s JOIN entities e ON e.id=s.entity_id WHERE \
                 s.entity_id=$1",
                &[entity.into()],
            )?,
            None => None,
        };
        if existing.is_none() {
            existing = self.candidate(project, &publication)?;
        }
        let fingerprint = digest(&content(&publication));
        let same = mapping.is_some_and(|row| text(&row, "published_hash") == fingerprint);
        if same {
            self.sql.query(
                "UPDATE shared_items SET heads=$3 WHERE project_id=$1 AND item_key=$2",
                &[project.into(), key.into(), stored(heads.ids())],
            )?;
            self.applied_key(project, "publication", key)?;
            return Ok(false);
        }
        let attachment = field(&publication, "attachment");
        if truthy(Some(attachment)) {
            let bytes = lenient_base64(&text_of(attachment, "data_base64"));
            let sha256: String = Sha256::digest(&bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            check(
                sha256 == text_of(attachment, "sha256"),
                "Adjunto alterado",
                422,
            )?;
        }
        let rows = self.sql.query(
            "SELECT document->>'author' AS author,id,received_from,document->>'created_at' AS \
             created_at
             FROM shared_events WHERE project_id=$1 AND payload->>'kind'='publication' AND \
             payload->>'key'=$2 ORDER BY id",
            &[project.into(), key.into()],
        )?;
        let provenance = crate::sql::jsons(&rows)?;
        let account = format!("shared:{project}");
        let found = existing.as_ref();
        let reuse = found.filter(|row| text(row, "account") == account);
        let same_local = match found.filter(|_| reuse.is_none()) {
            Some(row) => {
                let local = self.sql.query(
                    "SELECT text FROM fragments WHERE version_id=$1 ORDER BY ordinal",
                    &[text(row, "current_version_id").into()],
                )?;
                let ours = strings(texts(&local, "text"));
                let theirs = items(&publication, "fragments");
                let theirs = strings(theirs.iter().map(|f| text_of(f, "text")));
                (digest(&ours) == digest(&theirs)).then_some(row)
            }
            None => None,
        };
        let (entity, version) = match same_local {
            Some(row) => (text(row, "entity_id"), text(row, "current_version_id")),
            None => {
                let mut metadata = Data::default();
                if let Some(row) = found {
                    metadata = Data::new(row.json("data")?);
                }
                metadata.set("remote_processing", false);
                metadata.set("shared_project", project);
                metadata.set("shared_key", key);
                metadata.set("shared_conflict", versions.len() > 1);
                metadata.put("shared_provenance".into(), provenance.clone());
                let processing = field(&publication, "processing_key").clone();
                metadata.put("shared_processing_key".into(), processing);
                if truthy(Some(attachment)) {
                    metadata.put("attachment".into(), description(attachment));
                }
                self.import_publication(
                    directory,
                    project,
                    key,
                    chosen,
                    &publication,
                    reuse,
                    metadata,
                    &rows,
                )?
            }
        };
        self.sql.query(
            "UPDATE jobs SET payload=json_set(payload,'$.index_only',json('true')) WHERE \
             kind='process' AND payload->>'version_id'=$1 AND state IN('queued','waiting')",
            &[version.as_str().into()],
        )?;
        self.take_facts(project, key, &publication, &entity, &version, &provenance)?;
        self.sql.query(
            "INSERT INTO shared_items(project_id,item_key,entity_id,heads,published_hash) \
             VALUES($1,$2,$3,$4,$5)
             ON CONFLICT(project_id,item_key) DO UPDATE SET entity_id=excluded.entity_id,\
             heads=excluded.heads,published_hash=excluded.published_hash",
            &[
                project.into(),
                key.into(),
                entity.as_str().into(),
                stored(heads.ids()),
                fingerprint.into(),
            ],
        )?;
        self.applied_key(project, "publication", key)?;
        if same_local.is_none() {
            let baseline = self.source(directory, project, &entity, Some(key), None)?;
            let hash = input_hash(&baseline);
            self.checkpoint(project, &entity, key, &hash, strings([chosen.clone()]))?;
        }
        Ok(same_local.is_none())
    }

    /// Imports the publication as a source of this memory, `ingest` of the reference.
    #[allow(clippy::too_many_arguments)]
    fn import_publication(
        &self,
        directory: &Path,
        project: &str,
        key: &str,
        chosen: &str,
        publication: &JsValue,
        reuse: Option<&hub_store::Row>,
        metadata: Data,
        provenance: &[hub_store::Row],
    ) -> Result<(String, String)> {
        let column = |name: &str, fallback: String| {
            let kept = reuse.and_then(|row| row.text(name).map(str::to_owned));
            js(kept.unwrap_or(fallback))
        };
        let mut raw = vec![
            ("provider".into(), column("provider", "manual".into())),
            (
                "account".into(),
                column("account", format!("shared:{project}")),
            ),
            ("external_id".into(), column("external_id", key.into())),
            ("kind".into(), field(publication, "source_kind").clone()),
            ("title".into(), field(publication, "title").clone()),
            ("project_ids".into(), strings([project.to_owned()])),
        ];
        for (name, to) in [("url", "url"), ("occurred_at", "occurred_at")] {
            if truthy(publication.get(name)) {
                raw.push((to.into(), field(publication, name).clone()));
            }
        }
        let original = publication
            .get("attachment")
            .filter(|file| **file != JsValue::Null)
            .cloned()
            .unwrap_or_else(|| object([("shared_event", js(chosen))]));
        raw.push(("fragments".into(), field(publication, "fragments").clone()));
        raw.push(("metadata".into(), metadata.into_value()));
        raw.push(("original".into(), original));
        let author = provenance.first().map(|row| text(row, "author"));
        let actor = format!("shared:{}", author.unwrap_or_default());
        let prepared = sources::prepare(Some(&JsValue::Object(raw).to_serde()))?;
        let imported = sources::ingest(self.sql, directory, &prepared, &actor, false)?;
        Ok((imported.entity_id, imported.version_id))
    }

    fn take_facts(
        &self,
        project: &str,
        key: &str,
        publication: &JsValue,
        entity: &str,
        version: &str,
        provenance: &JsValue,
    ) -> Result<()> {
        let fragments = self.sql.query(
            "SELECT id,ordinal FROM fragments WHERE version_id=$1 ORDER BY ordinal",
            &[version.into()],
        )?;
        let said = items(publication, "fragments");
        for fact in items(publication, "facts") {
            let places: Vec<usize> = items(fact, "evidence")
                .iter()
                .map(|at| number(at) as usize)
                .collect();
            let message = "La evidencia no pertenece a esta fuente";
            check(places.iter().all(|at| *at < fragments.len()), message, 422)?;
            let (words, category) = (field(fact, "text"), field(fact, "category"));
            let quoted = places
                .iter()
                .map(|at| said.get(*at).cloned().unwrap_or(JsValue::Null));
            let shared = digest(&object([
                ("projectId", js(project)),
                ("key", js(key)),
                ("text", words.clone()),
                ("category", category.clone()),
                ("evidence", JsValue::Array(quoted.collect())),
            ]));
            let found = one(
                self.sql,
                "SELECT e.id FROM entities e WHERE e.kind='fact' AND \
                 (e.data->>'shared_fact_key'=$1 OR
                 (e.data->>'text'=$2 AND e.data->>'category'=$3 AND EXISTS(SELECT 1 FROM evidence \
                 ev JOIN fragments f ON f.id=ev.fragment_id WHERE ev.entity_id=e.id AND \
                 f.version_id=$4)))",
                &[
                    shared.as_str().into(),
                    param(Some(words)),
                    param(Some(category)),
                    version.into(),
                ],
            )?;
            let id = match found {
                Some(found) => {
                    let id = text(&found, "id");
                    self.sql.query(
                        "UPDATE entities SET data=json_set(data,'$.shared_provenance',json($2),\
                         '$.stale',json('false')) WHERE id=$1",
                        &[id.as_str().into(), stored(provenance.clone())],
                    )?;
                    id
                }
                None => {
                    let id = new_id();
                    let model = fact.get("model").cloned().unwrap_or(JsValue::Null);
                    let data = object([
                        ("text", words.clone()),
                        ("category", category.clone()),
                        ("review_state", js("pending")),
                        ("shared_fact_key", js(shared)),
                        ("shared_project", js(project)),
                        ("model", model),
                        ("shared_provenance", provenance.clone()),
                        ("stale", JsValue::Bool(false)),
                    ]);
                    let title = head(&to_text(words), 160).to_string_lossy();
                    self.sql.query(
                        "INSERT INTO entities(id,kind,title,data) VALUES($1,'fact',$2,$3)",
                        &[id.as_str().into(), title.into(), stored(data)],
                    )?;
                    id
                }
            };
            for at in places {
                let Some(fragment) = fragments.get(at) else {
                    continue;
                };
                self.sql.query(
                    "INSERT INTO evidence(entity_id,fragment_id) VALUES($1,$2) ON CONFLICT DO \
                     NOTHING",
                    &[id.as_str().into(), text(fragment, "id").into()],
                )?;
            }
            for (target, kind) in [(project, "project"), (entity, "derived_from")] {
                self.link(&id, target, kind)?;
            }
        }
        Ok(())
    }

    pub(super) fn link(&self, from: &str, to: &str, kind: &str) -> Result<()> {
        self.sql.query(
            "INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
            &[new_id().into(), from.into(), to.into(), kind.into()],
        )?;
        Ok(())
    }

    /// Publications, tables and tasks with contributions that are not in the local memory yet,
    /// as `(kind, project, key)`; at most twenty of each kind.
    pub fn pending(&self) -> Result<Vec<(bool, String, String)>> {
        let mut pending = Vec::new();
        for (objects, kind) in [(false, "publication"), (true, "object")] {
            let rows = self.sql.query(
                "SELECT DISTINCT project_id,payload->>'key' AS item_key FROM shared_events WHERE \
                 applied=0 AND payload->>'kind'=$1 LIMIT 20",
                &[kind.into()],
            )?;
            pending.extend(
                rows.iter()
                    .map(|row| (objects, text(row, "project_id"), text(row, "item_key"))),
            );
        }
        Ok(pending)
    }
}

/// Writes into the local memory what was received; the number of items it took.
pub async fn apply_pending(store: &Store) -> Result<usize> {
    let pending = in_transaction(store, |book| book.pending()).await?;
    let taken = pending.len();
    for (objects, project, key) in pending {
        let imported = with_originals(store, move |book, directory| match objects {
            true => book.materialize_object(&project, &key).map(|()| false),
            false => book.materialize(directory, &project, &key),
        })
        .await?;
        if imported {
            store.changed();
        }
    }
    Ok(taken)
}
