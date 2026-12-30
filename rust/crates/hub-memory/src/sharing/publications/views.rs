//! What is shown of the versions of a shared project and of who sent them.

use super::*;

struct Version {
    id: String,
    title: JsValue,
    facts: JsValue,
    fragments: f64,
}

#[derive(Default)]
struct Versions {
    heads: Vec<Version>,
    conflict: bool,
}

impl Book<'_, '_> {
    /// Heads of several keys without their text or files; only competing ones are compared.
    fn versions(
        &self,
        project: &str,
        keys: &[String],
        objects: bool,
    ) -> Result<HashMap<String, Versions>> {
        let mut found: HashMap<String, Versions> = HashMap::new();
        if keys.is_empty() {
            return Ok(found);
        }
        let (kind, projection) = match objects {
            false => (
                "publication",
                "payload->>'title' AS title,payload->'facts' AS \"facts:json\",\
                 json_array_length(payload,'$.fragments') AS fragments",
            ),
            true => (
                "object",
                "payload->>'$.value.title' AS title,'[]' AS \"facts:json\",0 AS fragments",
            ),
        };
        let query = format!(
            "SELECT id AS event_id,payload->>'key' AS item_key,payload->'previous' AS \
             \"previous:json\",{projection}
             FROM shared_events WHERE project_id=$1 AND payload->>'kind'=$2
             AND payload->>'key' IN (SELECT value FROM json_each($3)) ORDER BY id"
        );
        let wanted = stored(strings(keys.iter().cloned()));
        let rows = self
            .sql
            .query(&query, &[project.into(), kind.into(), wanted])?;
        let mut superseded: HashSet<(String, String)> = HashSet::new();
        for row in &rows {
            if let Some(JsValue::Array(previous)) = row.json("previous")? {
                let key = text(row, "item_key");
                let ids = previous.iter().filter_map(|id| string(Some(id)));
                superseded.extend(ids.map(|id| (key.clone(), id)));
            }
        }
        for row in &rows {
            let (key, id) = (text(row, "item_key"), text(row, "event_id"));
            if superseded.contains(&(key.clone(), id.clone())) {
                continue;
            }
            found.entry(key).or_default().heads.push(Version {
                id,
                title: row.text("title").map_or(JsValue::Null, js),
                facts: row.json("facts")?.cloned().unwrap_or(JsValue::Null),
                fragments: row.number("fragments").unwrap_or_default(),
            });
        }
        for versions in found.values_mut().filter(|v| v.heads.len() > 1) {
            let mut hashes = HashSet::new();
            for version in &versions.heads {
                let row = one(
                    self.sql,
                    "SELECT payload FROM shared_events WHERE project_id=$1 AND id=$2",
                    &[project.into(), version.id.as_str().into()],
                )?;
                let payload = row.as_ref().map(|row| row.json("payload")).transpose()?;
                if let Some(payload) = payload.flatten() {
                    hashes.insert(match objects {
                        false => digest(&version_content(payload)),
                        true => digest(field(payload, "value")),
                    });
                }
            }
            versions.conflict = hashes.len() > 1;
        }
        Ok(found)
    }

    /// `rows` of contributions with the name of their author.
    fn named(&self, policy: &JsValue, row: &hub_store::Row) -> Result<(String, JsValue)> {
        let key = text(row, "item_key");
        let mut value = Data::new(Some(&json(row)?));
        value.remove("item_key");
        let author = text(row, "author");
        let name = member(policy, &author)
            .map(|found| field(field(found, "identity"), "name").clone())
            .unwrap_or_else(|| js(author.as_str()));
        value.put(JsString::from("name"), name);
        Ok((key, value.into_value()))
    }

    /// Who sent each of `keys`, in the order of the log.
    fn contributors_of(
        &self,
        project: &str,
        keys: &[String],
    ) -> Result<HashMap<String, Vec<JsValue>>> {
        let mut found: HashMap<String, Vec<JsValue>> = HashMap::new();
        if keys.is_empty() {
            return Ok(found);
        }
        let policy = self.get(project)?.policy;
        let rows = self.sql.query(
            "SELECT e.id,e.document->>'author' AS author,
             e.payload->>'agent' AS agent,e.received_from,e.document->>'created_at' AS created_at,
             CASE WHEN e.payload->>'kind'='observation' THEN (
               SELECT target.payload->>'key' FROM shared_events target
               WHERE target.project_id=e.project_id AND target.id=e.payload->>'publication'
             ) ELSE e.payload->>'key' END AS item_key
             FROM shared_events e
             WHERE e.project_id=$1 AND (
               e.payload->>'key' IN (SELECT value FROM json_each($2))
               OR (e.payload->>'kind'='observation' AND e.payload->>'publication' IN (
                 SELECT id FROM shared_events WHERE project_id=$1
                   AND payload->>'key' IN (SELECT value FROM json_each($2))
               ))
             ) ORDER BY e.seq",
            &[project.into(), stored(strings(keys.iter().cloned()))],
        )?;
        for row in &rows {
            let (key, value) = self.named(&policy, row)?;
            if !key.is_empty() {
                found.entry(key).or_default().push(value);
            }
        }
        Ok(found)
    }

    /// Every shared item of a project with its versions and contributors.
    pub fn publications(&self, project: &str) -> Result<JsValue> {
        let sources = self.sql.query(
            "SELECT item_key,entity_id FROM shared_items WHERE project_id=$1 ORDER BY item_key",
            &[project.into()],
        )?;
        let objects = self.sql.query(
            "SELECT item_key,local_id FROM shared_objects WHERE project_id=$1",
            &[project.into()],
        )?;
        let source_keys = texts(&sources, "item_key");
        let object_keys = texts(&objects, "item_key");
        let mut keys = source_keys.clone();
        keys.extend(object_keys.iter().cloned());
        keys.sort_unstable();
        keys.dedup();
        let publications = self.versions(project, &source_keys, false)?;
        let shared = self.versions(project, &object_keys, true)?;
        let contributors = self.contributors_of(project, &keys)?;
        let item = |row: &hub_store::Row, local: &str, found: &HashMap<String, Versions>| {
            let key = text(row, "item_key");
            let entry = found.get(&key);
            let version = |v: &Version| {
                object([
                    ("event_id", js(v.id.as_str())),
                    ("title", v.title.clone()),
                    ("facts", v.facts.clone()),
                    ("fragments", JsValue::Number(v.fragments)),
                ])
            };
            let versions = entry.map(|e| e.heads.iter().map(version).collect());
            let who = contributors.get(&key).cloned().unwrap_or_default();
            object([
                ("key", js(key.as_str())),
                ("entity_id", row.text(local).map_or(JsValue::Null, js)),
                ("contributors", JsValue::Array(who)),
                ("conflict", JsValue::Bool(entry.is_some_and(|e| e.conflict))),
                ("versions", JsValue::Array(versions.unwrap_or_default())),
            ])
        };
        let mut all: Vec<JsValue> = sources
            .iter()
            .map(|row| item(row, "entity_id", &publications))
            .collect();
        all.extend(objects.iter().map(|row| item(row, "local_id", &shared)));
        Ok(JsValue::Array(all))
    }

    /// Who sent the versions of `key`.
    pub fn contributors(&self, project: &str, key: &str) -> Result<JsValue> {
        let policy = self.get(project)?.policy;
        let rows = self.sql.query(
            "SELECT id,document->>'author' AS author,payload->>'agent' AS agent,received_from,\
             document->>'created_at' AS created_at
             FROM shared_events WHERE project_id=$1 AND (payload->>'key'=$2 OR \
             (payload->>'kind'='observation' AND payload->>'publication' IN
             (SELECT id FROM shared_events WHERE project_id=$1 AND payload->>'key'=$2))) \
             ORDER BY seq",
            &[project.into(), key.into()],
        )?;
        let mut found = Vec::new();
        for row in &rows {
            found.push(self.named(&policy, row)?.1);
        }
        Ok(JsValue::Array(found))
    }

    /// A version with its origin, without the bytes of its file.
    pub fn version(&self, project: &str, event: &str) -> Result<JsValue> {
        self.member(project, false)?;
        let row = one(
            self.sql,
            "SELECT document,payload,received_from
             FROM shared_events WHERE id=$1 AND project_id=$2 AND payload->>'kind' \
             IN('publication','object')",
            &[event.into(), project.into()],
        )?;
        let Some(row) = row else {
            return Err(ContractError::new(404, "Versión compartida inexistente").into());
        };
        let of = |name: &str| Ok::<_, Error>(row.json(name)?.cloned().unwrap_or(JsValue::Null));
        let (document, mut payload) = (of("document")?, of("payload")?);
        if text_of(&payload, "kind") == "publication" {
            let file = field(&payload, "attachment");
            let described = truthy(Some(file)).then(|| description(file));
            payload = with(&payload, "attachment", described.unwrap_or(JsValue::Null));
        }
        Ok(object([
            ("event_id", js(event)),
            ("author", field(&document, "author").clone()),
            ("agent", field(&payload, "agent").clone()),
            ("created_at", field(&document, "created_at").clone()),
            (
                "received_from",
                row.text("received_from").map_or(JsValue::Null, js),
            ),
            ("payload", payload),
        ]))
    }
}
