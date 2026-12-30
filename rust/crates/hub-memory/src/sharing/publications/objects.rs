//! The tables and tasks a shared project exchanges.

use super::*;

impl Book<'_, '_> {
    /// Heads of the table or task published under `key`.
    pub(super) fn object_heads(&self, project: &str, key: &str) -> Result<Heads> {
        let rows = self.sql.query(
            "SELECT id,payload FROM shared_events WHERE project_id=$1 AND \
             payload->>'kind'='object' AND payload->>'key'=$2 ORDER BY id",
            &[project.into(), key.into()],
        )?;
        let mut all = Vec::new();
        for row in &rows {
            let payload = row.json("payload")?.cloned().unwrap_or(JsValue::Null);
            all.push((text(row, "id"), payload));
        }
        let superseded: HashSet<String> = all
            .iter()
            .flat_map(|(_, payload)| items(payload, "previous"))
            .filter_map(|id| string(Some(id)))
            .collect();
        all.retain(|(id, _)| !superseded.contains(id));
        Ok(Heads(all))
    }

    /// Shares the current form of a table or task of the project.
    pub fn publish_object(
        &self,
        project: &str,
        local: &str,
        key: Option<&str>,
        agent: Option<&AgentContext>,
    ) -> Result<JsValue> {
        let collection = one(
            self.sql,
            "SELECT e.* FROM entities e JOIN links l ON l.from_id=e.id AND l.type='project' AND \
             l.to_id=$2 WHERE e.id=$1 AND e.kind='collection'",
            &[local.into(), project.into()],
        )?;
        let task = one(
            self.sql,
            "SELECT * FROM tasks WHERE id=$1 AND project_id=$2",
            &[local.into(), project.into()],
        )?;
        let message = "Publicá una colección o tarea de este proyecto";
        check(collection.is_some() || task.is_some(), message, 404)?;
        let mapping = one(
            self.sql,
            "SELECT item_key FROM shared_objects WHERE project_id=$1 AND local_id=$2",
            &[project.into(), local.into()],
        )?;
        let item = match (mapping, key) {
            (Some(mapping), _) => text(&mapping, "item_key"),
            (None, Some(key)) => key.to_owned(),
            (None, None) => {
                let external = task
                    .as_ref()
                    .filter(|t| !text(t, "external_key").is_empty());
                match external {
                    Some(task) => {
                        let value = |name: &str| task.text(name).map_or(JsValue::Null, js);
                        let origin = [value("external_site"), value("external_key")];
                        format!("task:{}", digest(&JsValue::Array(origin.into())))
                    }
                    None if collection.is_some() => format!("collection:{local}"),
                    None => format!("task:{local}"),
                }
            }
        };
        let value = match (&collection, &task) {
            (Some(collection), _) => self.table(collection, local)?,
            (None, Some(task)) => {
                let value = |name: &str| task.text(name).map_or(JsValue::Null, js);
                object([
                    ("kind", js("task")),
                    ("title", value("title")),
                    ("description", js(text(task, "description"))),
                    ("status", value("status")),
                    ("external_url", value("external_url")),
                ])
            }
            (None, None) => JsValue::Null,
        };
        let heads = self.object_heads(project, &item)?;
        let fingerprint = digest(&value);
        self.sql.query(
            "INSERT INTO shared_objects(project_id,item_key,local_id,heads) \
             VALUES($1,$2,$3,'[]') ON CONFLICT(project_id,item_key) DO NOTHING",
            &[project.into(), item.as_str().into(), local.into()],
        )?;
        let known = heads
            .0
            .iter()
            .any(|(_, payload)| digest(field(payload, "value")) == fingerprint);
        if let Some((first, _)) = heads.0.first().filter(|_| known) {
            return Ok(published(&item, first, true));
        }
        let payload = object([
            ("kind", js("object")),
            ("key", js(item.as_str())),
            ("previous", heads.ids()),
            (
                "agent",
                agent.map_or(JsValue::Null, |a| js(a.agent_id.as_str())),
            ),
            ("value", value),
        ]);
        let payload = validate_payload(&payload).map_err(net)?;
        let event = self.append(project, &payload)?;
        let id = text_of(&event, "id");
        self.sql.query(
            "UPDATE shared_objects SET published_hash=$3,heads=$4 WHERE project_id=$1 AND \
             item_key=$2",
            &[
                project.into(),
                item.as_str().into(),
                fingerprint.into(),
                stored(strings([id.clone()])),
            ],
        )?;
        self.applied(&id)?;
        Ok(published(&item, &id, false))
    }

    /// A collection as it is shared: references of this memory travel as their titles.
    fn table(&self, collection: &hub_store::Row, local: &str) -> Result<JsValue> {
        let data = Data::new(collection.json("data")?);
        let fields = match data.some("fields") {
            Some(JsValue::Array(fields)) => fields.clone(),
            _ => Vec::new(),
        };
        let records = self.sql.query(
            "SELECT id,idempotency_key,\"values\" FROM collection_records WHERE collection_id=$1 \
             ORDER BY id",
            &[local.into()],
        )?;
        let mut rows = Vec::new();
        for record in &records {
            let mut values = Data::new(record.json("values")?);
            for field_of in &fields {
                let key = text_of(field_of, "key");
                if text_of(field_of, "type") != "entity" || !values.truthy(&key) {
                    continue;
                }
                let reference = one(
                    self.sql,
                    "SELECT title FROM entities WHERE id=$1",
                    &[param(values.get(&key))],
                )?;
                let title = reference.and_then(|row| row.text("title").map(str::to_owned));
                let title = title.unwrap_or_else(|| "Referencia no disponible".into());
                values.set(&key, title);
            }
            let key = record.text("idempotency_key").map(str::to_owned);
            rows.push((
                key.unwrap_or_else(|| text(record, "id")),
                values.into_value(),
            ));
        }
        rows.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
        let rows = rows
            .into_iter()
            .map(|(key, values)| object([("key", js(key)), ("values", values)]));
        let fields = fields
            .iter()
            .map(|field_of| match text_of(field_of, "type") {
                kind if kind == "entity" => with(field_of, "type", js("text")),
                _ => field_of.clone(),
            });
        let description = data.some("description").cloned();
        Ok(object([
            ("kind", js("collection")),
            ("title", js(text(collection, "title"))),
            ("description", description.unwrap_or_else(|| js(""))),
            ("fields", JsValue::Array(fields.collect())),
            ("rows", JsValue::Array(rows.collect())),
        ]))
    }

    /// Replaces the local table or task of `key` with its latest version.
    pub fn materialize_object(&self, project: &str, key: &str) -> Result<()> {
        let heads = self.object_heads(project, key)?;
        let Some((chosen, payload)) = heads.0.first() else {
            return Ok(());
        };
        let value = field(payload, "value");
        let mapping = one(
            self.sql,
            "SELECT * FROM shared_objects WHERE project_id=$1 AND item_key=$2",
            &[project.into(), key.into()],
        )?;
        let local = mapping.as_ref().map(|row| text(row, "local_id"));
        let local = local.unwrap_or_else(new_id);
        let fingerprint = digest(value);
        let current = mapping.is_some_and(|row| text(&row, "published_hash") == fingerprint);
        let origin = format!("shared:{chosen}");
        if !current && text_of(value, "kind") == "collection" {
            let data = object([
                ("fields", field(value, "fields").clone()),
                ("schema_version", JsValue::Number(1.0)),
                ("description", field(value, "description").clone()),
                ("shared_project", js(project)),
                ("shared_event", js(chosen.as_str())),
            ]);
            self.sql.query(
                "INSERT INTO entities(id,kind,title,data) VALUES($1,'collection',$2,$3)
                 ON CONFLICT(id) DO UPDATE SET title=excluded.title,data=excluded.data,\
                 updated_at=now()",
                &[
                    local.as_str().into(),
                    text_of(value, "title").into(),
                    stored(data),
                ],
            )?;
            self.link(&local, project, "project")?;
            // Earlier versions stay whole in the log.
            self.sql.query(
                "DELETE FROM collection_records WHERE collection_id=$1",
                &[local.as_str().into()],
            )?;
            for row in items(value, "rows") {
                let record = object([
                    ("values", field(row, "values").clone()),
                    ("idempotency_key", field(row, "key").clone()),
                ]);
                records::add(self.sql, &local, Some(&record.to_serde()), &origin)?;
            }
        } else if !current {
            let of = |name: &str| param(value.get(name));
            self.sql.query(
                "INSERT INTO tasks(id,project_id,kind,title,description,status,origin,\
                 external_url,created_by,updated_by)
                 VALUES($1,$2,'pending',$3,$4,$5,'agent',$6,$7,$7) ON CONFLICT(id) DO UPDATE SET \
                 title=excluded.title,description=excluded.description,
                 status=excluded.status,updated_by=excluded.updated_by,updated_at=now()",
                &[
                    local.as_str().into(),
                    project.into(),
                    of("title"),
                    of("description"),
                    of("status"),
                    of("external_url"),
                    origin.into(),
                ],
            )?;
        }
        self.sql.query(
            "INSERT INTO shared_objects(project_id,item_key,local_id,heads,published_hash) \
             VALUES($1,$2,$3,$4,$5)
             ON CONFLICT(project_id,item_key) DO UPDATE SET heads=excluded.heads,\
             published_hash=excluded.published_hash",
            &[
                project.into(),
                key.into(),
                local.into(),
                stored(heads.ids()),
                fingerprint.into(),
            ],
        )?;
        self.applied_key(project, "object", key)
    }
}
