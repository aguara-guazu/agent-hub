//! Joins a duplicated project into another one. What gives permission over a project, such as the
//! identity it is shared with, a schedule or an automation, never moves to the other.

use std::collections::HashMap;
use std::sync::LazyLock;

use hub_contracts::error::check;
use hub_contracts::interhub::INTERHUB_CHANNEL_KIND;
use hub_contracts::memory::{id, instant};
use hub_contracts::schema::{Schema, object};
use hub_js::{JsValue, parse_date};
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};

use crate::connectors::jira_settings::effective_site;
use crate::data::{Data, canonical, js, list, object as value, string};
use crate::error::Result;
use crate::projects::entities::{Entity, FOLDER, audit, check_jira_key, find, require_entity};
use crate::projects::memories;
use crate::sql::{count, exists, one, text, texts};

pub static INPUT: LazyLock<Schema> = LazyLock::new(|| {
    let different = |input: &Value| Ok(input["from_id"] != input["into_id"]);
    object(vec![
        ("from_id", id()),
        ("into_id", id()),
        ("expected_from_updated_at", instant()),
        ("expected_into_updated_at", instant()),
    ])
    .strict()
    .refine_with(different, "Elige dos proyectos distintos")
});

/// Properties of a project that the other one never takes by itself.
const OWN: [&str; 7] = [
    "remote_processing",
    "memory_state",
    "merged_into",
    "folders",
    "company_id",
    "jira_project_key",
    "jira_site_url",
];

/// Fragments of `$1` that are not of a source kept in it, which `$3` lists.
const MOVABLE: &str = "project_id=$1 AND fragment_id NOT IN (SELECT f.id FROM fragments f JOIN \
                       versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE \
                       s.entity_id IN (SELECT value FROM json_each($3)))";

const GUIDANCE: &str = "El origen y sus datos se conservan archivados. Los campos en conflicto y \
                        las referencias retenidas requieren revisión; no se transfirieron \
                        permisos ni automatizaciones. Los conectores retenidos siguen importando \
                        al origen privado; la persona puede reasignarlos explícitamente.";
const KEPT_SOURCE: &str = "Fuente retenida en el origen; si la persona desea compartirla, \
                           vincúlala explícitamente al destino y publícala individualmente con \
                           memory_publish_source.";

struct Merge<'a> {
    sql: &'a Transaction<'a>,
    from: Entity,
    into: Entity,
    actor: &'a str,
    /// Where the other people would see what is private now.
    shared: bool,
    /// Sources that stay in the origin.
    private: Vec<Entity>,
    /// What stays with a reference to the origin.
    retained: Vec<JsValue>,
    moved: Data,
}

impl Merge<'_> {
    fn retain(&mut self, table: &str, count: f64, reason: &str) {
        let kept = [
            ("table", js(table)),
            ("count", js(count)),
            ("reason", js(reason)),
        ];
        self.retained.push(value(kept));
    }

    fn is_private(&self, id: &str) -> bool {
        self.private.iter().any(|source| source.id == id)
    }

    fn private_ids(&self) -> Param {
        list(self.private.iter().map(|source| &source.id))
    }

    /// `id`, or the destination when it is the origin.
    fn instead<'b>(&'b self, id: &'b str) -> &'b str {
        if id == self.from.id {
            &self.into.id
        } else {
            id
        }
    }

    fn replaced(&self, projects: &[JsValue]) -> JsValue {
        let from = js(self.from.id.as_str());
        let mut kept: Vec<JsValue> = Vec::new();
        for project in projects {
            let project = match *project == from {
                true => js(self.into.id.as_str()),
                false => project.clone(),
            };
            if !kept.contains(&project) {
                kept.push(project);
            }
        }
        JsValue::Array(kept)
    }

    /// The properties of the destination, and those of the origin that say something else.
    fn properties(&self) -> Result<(Data, Vec<String>)> {
        let (from, into) = (&self.from.data, &self.into.data);
        let mut data = into.clone();
        let jira = from.truthy("jira_project_key");
        if jira {
            let site = |data: &Data| effective_site(self.sql, data.get("jira_site_url"));
            let same = from.get("jira_project_key") == into.get("jira_project_key");
            let same = same && site(from)? == site(into)?;
            let message = "Los proyectos tienen claves o sitios Jira distintos; no se pueden \
                           unificar dos proyectos Jira";
            check(!into.truthy("jira_project_key") || same, message, 409)?;
            if !into.truthy("jira_project_key") {
                let own = |key: &str| from.get(key).cloned().unwrap_or(JsValue::Null);
                data.put("jira_project_key".into(), own("jira_project_key"));
                if from.truthy("jira_site_url") {
                    data.put("jira_site_url".into(), own("jira_site_url"));
                } else {
                    data.remove("jira_site_url");
                }
            }
        }
        let mut conflicts = Vec::new();
        let JsValue::Object(entries) = from.value() else {
            return Ok((data, conflicts));
        };
        for (key, own) in entries {
            let name = key.to_string_lossy();
            let current = data.get(&name);
            let differs = current.is_none_or(|current| canonical(current) != canonical(own));
            let empty = data.some(&name).is_none() || data.string(&name).as_deref() == Some("");
            if OWN.contains(&name.as_str()) || !empty {
                if differs {
                    conflicts.push(name);
                }
            } else {
                data.put(key.clone(), own.clone());
            }
        }
        if from.get("remote_processing") == Some(&JsValue::Bool(false)) {
            data.set("remote_processing", false);
        }
        let folders = folders(into, from)?;
        if !folders.is_empty() {
            data.set("folders", folders);
        }
        Ok((data, conflicts))
    }

    fn links(&mut self) -> Result<()> {
        let query = "SELECT * FROM links WHERE from_id=$1 OR to_id=$1";
        let links = self.sql.query(query, &[self.from.id.as_str().into()])?;
        let mut moved = 0;
        for link in &links {
            let of = |key: &str| text(link, key);
            let (id, kind, a, b) = (of("id"), of("type"), of("from_id"), of("to_id"));
            if self.shared && kind == "project" && b == self.from.id {
                let derived = exists(
                    self.sql,
                    "SELECT 1 FROM evidence ev JOIN fragments f ON f.id=ev.fragment_id JOIN \
                     versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE \
                     ev.entity_id=$1 AND s.entity_id IN (SELECT value FROM json_each($2)) LIMIT 1",
                    &[a.as_str().into(), self.private_ids()],
                )?;
                if self.is_private(&a) || derived {
                    let reason =
                        format!("Enlace privado {id}: su fuente no se publica automáticamente");
                    self.retain("links", 1.0, &reason);
                    continue;
                }
            }
            let a = self.instead(&a).to_owned();
            let b = self.instead(&b).to_owned();
            let query = "SELECT id FROM links WHERE from_id=$1 AND to_id=$2 AND type=$3";
            let ends = [a.as_str().into(), b.as_str().into(), kind.as_str().into()];
            let known = match a == b {
                true => None,
                false => one(self.sql, query, &ends)?,
            };
            // Which company a project is of, and two links that say different things, are for the
            // person to decide.
            if a == b || known.is_some() || kind == "company" {
                if let Some(known) = known {
                    let query = "INSERT OR IGNORE INTO link_evidence(link_id,fragment_id) SELECT \
                                 $2,fragment_id FROM link_evidence WHERE link_id=$1";
                    let ends = [id.as_str().into(), text(&known, "id").into()];
                    self.sql.query(query, &ends)?;
                }
                let reason = format!(
                    "Enlace {id}: autorreferencia, colisión o empresa; conservado en el origen"
                );
                self.retain("links", 1.0, &reason);
                continue;
            }
            let query = "UPDATE links SET from_id=$2,to_id=$3 WHERE id=$1";
            self.sql.query(query, &[id.into(), a.into(), b.into()])?;
            moved += 1;
        }
        self.moved.set("links", moved);
        Ok(())
    }

    /// What belongs to a project by a column of its own.
    fn rows(&mut self) -> Result<()> {
        let ends = [
            self.from.id.as_str().into(),
            self.into.id.as_str().into(),
            self.private_ids(),
        ];
        let query = format!(
            "INSERT OR IGNORE INTO fragment_projects(fragment_id,project_id) SELECT \
             fragment_id,$2 FROM fragment_projects WHERE {MOVABLE}"
        );
        self.sql.query(&query, &ends)?;
        let query = format!("DELETE FROM fragment_projects WHERE {MOVABLE}");
        self.sql.query(&query, &ends)?;
        for table in ["tasks", "agent_notes", "agent_sessions", "chat_channels"] {
            let own = match table {
                "chat_channels" => format!(" AND kind<>'{INTERHUB_CHANNEL_KIND}'"),
                _ => String::new(),
            };
            let query =
                format!("UPDATE {table} SET project_id=$2 WHERE project_id=$1{own} RETURNING id");
            let moved = self.sql.query(&query, &ends[..2])?;
            self.moved.set(table, moved.len());
        }
        for table in ["connectors", "rules"] {
            let query = format!(
                "SELECT id,project_ids FROM {table} WHERE EXISTS(SELECT 1 FROM \
                 json_each(project_ids) WHERE value=$1)"
            );
            let rows = self.sql.query(&query, &ends[..1])?;
            if self.shared {
                if !rows.is_empty() {
                    let reason = "La importación futura conserva su ámbito privado";
                    self.retain(&format!("{table}.project_ids"), rows.len() as f64, reason);
                }
                continue;
            }
            for row in &rows {
                let Some(JsValue::Array(projects)) = row.json("project_ids")? else {
                    continue;
                };
                let query = format!("UPDATE {table} SET project_ids=$2 WHERE id=$1");
                let projects = Param::Json(self.replaced(projects));
                self.sql
                    .query(&query, &[text(row, "id").into(), projects])?;
            }
            self.moved.set(table, rows.len());
        }
        Ok(())
    }

    /// The entities that name the origin, and its memories that had a key of the destination.
    /// Texts, originals and signed content stay as they are.
    fn entities(&mut self) -> Result<Vec<JsValue>> {
        let entities = find(
            self.sql,
            "SELECT * FROM entities WHERE id<>$1 AND id<>$2 AND (data->>'project_id'=$1 OR \
             data->>'memory_project_id'=$1 OR data->>'candidate_project_id'=$1 OR EXISTS(SELECT 1 \
             FROM json_each(data->'project_ids') WHERE value=$1))",
            &[self.from.id.as_str().into(), self.into.id.as_str().into()],
        )?;
        let mut moved = 0;
        for entity in entities
            .iter()
            .filter(|entity| !self.is_private(&entity.id))
        {
            let mut next = entity.data.clone();
            for key in ["project_id", "memory_project_id", "candidate_project_id"] {
                if next.string(key).as_ref() == Some(&self.from.id) {
                    next.set(key, self.into.id.as_str());
                }
            }
            if let Some(JsValue::Array(projects)) = entity.data.get("project_ids") {
                next.put("project_ids".into(), self.replaced(projects));
            }
            let query = "UPDATE entities SET data=$2,updated_at=now() WHERE id=$1";
            self.sql
                .query(query, &[entity.id.as_str().into(), (&next).into()])?;
            let (before, after) = (entity.data.value().clone(), next.into_value());
            let action = "project_merged_reference";
            audit(self.sql, &entity.id, action, self.actor, before, after)?;
            moved += 1;
        }
        let conflicts = match self.shared {
            true => Vec::new(),
            false => self.memories(&entities)?,
        };
        self.moved.set("entities", moved);
        Ok(conflicts)
    }

    /// The memories move under the key of the destination. Of two with the same key the one that
    /// is active stays, or else the newest.
    fn memories(&mut self, before: &[Entity]) -> Result<Vec<JsValue>> {
        let changed: HashMap<&str, &str> = before
            .iter()
            .map(|entity| (entity.id.as_str(), entity.updated_at.as_str()))
            .collect();
        let prefix = format!("memory:{}:", self.from.id);
        let rows = self.sql.query(
            "SELECT s.id AS source_id,s.external_id,s.account,s.provider,e.id,e.data,e.updated_at \
             FROM sources s JOIN entities e ON e.id=s.entity_id WHERE e.data->>'agent_memory' IN \
             (1,'true') AND substr(s.external_id,1,length($1))=$1 ORDER BY e.updated_at DESC,e.id",
            &[prefix.as_str().into()],
        )?;
        let is_active = |row: &Row| -> Result<bool> {
            let data = Data::new(row.json("data")?);
            Ok(data.string("memory_state").as_deref() != Some("archived"))
        };
        let mut conflicts = Vec::new();
        for memory in &rows {
            let (id, source) = (text(memory, "id"), text(memory, "source_id"));
            let key = text(memory, "external_id");
            let key = key.strip_prefix(&prefix).unwrap_or_default();
            let external = format!("memory:{}:{key}", self.into.id);
            let known = one(
                self.sql,
                "SELECT s.id AS source_id,e.id,e.data,e.updated_at FROM sources s JOIN entities e \
                 ON e.id=s.entity_id WHERE s.provider=$1 AND s.account=$2 AND s.external_id=$3",
                &[
                    text(memory, "provider").into(),
                    text(memory, "account").into(),
                    external.as_str().into(),
                ],
            )?;
            if let Some(known) = known {
                let (active, other) = (is_active(memory)?, is_active(&known)?);
                let updated = text(memory, "updated_at");
                let updated = changed.get(id.as_str()).copied().unwrap_or(&updated);
                let newer = parse_date(updated) > parse_date(&text(&known, "updated_at"));
                let stays = if active == other { newer } else { active };
                let (winner, loser) = match stays {
                    true => (memory, &known),
                    false => (&known, memory),
                };
                let (winner, lost) = (text(winner, "id"), text(loser, "source_id"));
                let loser = require_entity(self.sql, &text(loser, "id"), None)?;
                let query = "UPDATE sources SET external_id=$2 WHERE id=$1";
                let aside = format!("memory-merged:{lost}:{key}");
                self.sql.query(query, &[lost.into(), aside.into()])?;
                let mut input = json!({
                    "id": loser.id,
                    "action": "archive",
                    "reason": "Clave duplicada al unificar proyectos",
                    "expected_updated_at": loser.updated_at,
                });
                if active || other {
                    input["duplicate_of"] = json!(winner);
                }
                memories::manage(self.sql, &input, self.actor)?;
                conflicts.push(value([
                    ("key", js(key)),
                    ("active_id", js(winner)),
                    ("archived_id", js(loser.id)),
                ]));
                if !stays {
                    continue;
                }
            }
            let query = "UPDATE sources SET external_id=$2 WHERE id=$1";
            self.sql.query(query, &[source.into(), external.into()])?;
        }
        Ok(conflicts)
    }

    fn records(&mut self) -> Result<()> {
        let rows = self.sql.query(
            "SELECT r.id,r.collection_id,r.\"values\",c.data->'fields' AS \"fields:json\" FROM \
             collection_records r JOIN entities c ON c.id=r.collection_id WHERE EXISTS(SELECT 1 \
             FROM json_each(r.\"values\") WHERE value=$1)",
            &[self.from.id.as_str().into()],
        )?;
        let mut moved = 0;
        for row in &rows {
            let before = Data::new(row.json("values")?);
            let mut values = before.clone();
            let fields = match row.json("fields")? {
                Some(JsValue::Array(fields)) => fields.as_slice(),
                _ => &[],
            };
            for field in fields {
                let key = string(field.get("key")).unwrap_or_default();
                if string(field.get("type")).as_deref() == Some("entity")
                    && values.string(&key).as_ref() == Some(&self.from.id)
                {
                    values.set(&key, self.into.id.as_str());
                }
            }
            if canonical(values.value()) == canonical(before.value()) {
                continue;
            }
            let id = text(row, "id");
            let query = "UPDATE collection_records SET \"values\"=$2,updated_at=now() WHERE id=$1";
            self.sql
                .query(query, &[id.as_str().into(), (&values).into()])?;
            let told = |values: Data| {
                value([
                    ("record_id", js(id.as_str())),
                    ("values", values.into_value()),
                ])
            };
            let (before, after) = (told(before), told(values));
            let collection = text(row, "collection_id");
            let action = "project_merged_record";
            audit(self.sql, &collection, action, self.actor, before, after)?;
            moved += 1;
        }
        self.moved.set("collection_records", moved);
        Ok(())
    }

    /// Tells every other column that still names the origin, such as those of permissions and of
    /// history.
    fn left_behind(&mut self) -> Result<()> {
        let query = "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE \
                     'sqlite_%'";
        let plain = |name: &String| name.bytes().all(|c| c.is_ascii_lowercase() || c == b'_');
        let tables = texts(&self.sql.query(query, &[])?, "name");
        for table in tables.iter().filter(|name| plain(name)) {
            let query = format!(
                "SELECT name FROM pragma_table_info('{table}') WHERE name IN \
                 ('project_id','delegation_project_id','requester_project_id','target_project_id')"
            );
            for column in texts(&self.sql.query(&query, &[])?, "name") {
                let query = format!("SELECT count(*) AS n FROM {table} WHERE {column}=$1");
                let rows = one(self.sql, &query, &[self.from.id.as_str().into()])?;
                let rows = count(rows.as_ref(), "n");
                if rows > 0.0 {
                    let reason = "Permiso, automatización o historial conservado con su alcance \
                                  original";
                    self.retain(&format!("{table}.{column}"), rows, reason);
                }
            }
        }
        Ok(())
    }
}

/// The folders of both projects, those of the destination first.
fn folders(into: &Data, from: &Data) -> Result<Vec<String>> {
    let mut folders: Vec<String> = Vec::new();
    let mut add = |folder: &Value| -> Result<()> {
        let folder = FOLDER.parse(Some(folder))?;
        let folder = folder.as_str().unwrap_or_default();
        let folder = folder.trim_end_matches(['/', '\\']);
        let folder = if folder.is_empty() { "/" } else { folder };
        if !folders.iter().any(|known| known == folder) {
            folders.push(folder.to_owned());
        }
        Ok(())
    };
    for data in [into, from] {
        if let Some(JsValue::Array(items)) = data.get("folders") {
            for item in items {
                add(&item.to_serde())?;
            }
        }
    }
    for data in [into, from] {
        let path = data.get("local_path").map(JsValue::to_serde);
        if let Some(path) = path.filter(|path| FOLDER.parse(Some(path)).is_ok()) {
            add(&path)?;
        }
    }
    let message = "La unión supera 20 carpetas; revisa las carpetas antes de unificar";
    check(folders.len() <= 20, message, 409)?;
    Ok(folders)
}

pub fn merge(sql: &Transaction<'_>, input: &Value, actor: &str) -> Result<JsValue> {
    let project = |key: &str| {
        let id = input[key].as_str().unwrap_or_default();
        require_entity(sql, id, Some("project"))
    };
    let (from, into) = (project("from_id")?, project("into_id")?);
    let same = input["expected_from_updated_at"] == from.updated_at.as_str()
        && input["expected_into_updated_at"] == into.updated_at.as_str();
    let message = "Un proyecto cambió; vuelve a leer ambos antes de unificar";
    check(same, message, 409)?;
    let merged = from.data.truthy("merged_into") || into.data.truthy("merged_into");
    check(!merged, "Un proyecto ya fue unificado", 409)?;
    let is_shared = |project: &Entity| {
        let query = "SELECT id FROM shared_projects WHERE id=$1";
        exists(sql, query, &[project.id.as_str().into()])
    };
    let message = "El origen es compartido: conserva su identidad y úsalo como destino";
    check(!is_shared(&from)?, message, 409)?;
    // They keep the scope they were given: archiving the project would leave them running.
    let running = exists(
        sql,
        "SELECT project_id FROM project_automation WHERE project_id=$1 AND enabled=1 UNION ALL \
         SELECT project_id FROM schedules WHERE project_id=$1 AND state='active'",
        &[from.id.as_str().into()],
    )?;
    let message = "Pausa las automatizaciones y los horarios del origen antes de unificar; sus \
                   permisos no se transfieren";
    check(!running, message, 409)?;
    let shared = is_shared(&into)?;
    let private = match shared {
        true => find(
            sql,
            "SELECT DISTINCT e.* FROM entities e LEFT JOIN sources s ON s.entity_id=e.id WHERE \
             (s.id IS NOT NULL OR e.data->>'agent_memory' IN (1,'true')) AND \
             (e.data->>'memory_project_id'=$1 OR EXISTS(SELECT 1 FROM links l WHERE \
             l.from_id=e.id AND l.to_id=$1 AND l.type='project') OR EXISTS(SELECT 1 FROM \
             fragments f JOIN versions v ON v.id=f.version_id JOIN fragment_projects fp ON \
             fp.fragment_id=f.id WHERE v.source_id=s.id AND fp.project_id=$1))",
            &[from.id.as_str().into()],
        )?,
        false => Vec::new(),
    };
    let mut merge = Merge {
        sql,
        from,
        into,
        actor,
        shared,
        private,
        retained: Vec::new(),
        moved: Data::default(),
    };
    let (data, conflicts) = merge.properties()?;
    merge.links()?;
    merge.rows()?;
    let memory_conflicts = merge.entities()?;
    merge.records()?;
    merge.left_behind()?;

    let mut left = merge.from.data.clone();
    left.set("memory_state", "archived");
    left.set("merged_into", merge.into.id.as_str());
    if merge.from.data.truthy("jira_project_key") {
        left.remove("jira_project_key");
        left.remove("jira_site_url");
    }
    let Merge {
        from,
        into,
        private,
        retained,
        moved,
        ..
    } = merge;
    for (project, data) in [(&into, &data), (&from, &left)] {
        let query = "UPDATE entities SET data=$2,updated_at=now() WHERE id=$1";
        sql.query(query, &[project.id.as_str().into(), data.into()])?;
    }
    check_jira_key(sql, Some(&into.id), &data)?;
    let (moved, retained) = (moved.into_value(), JsValue::Array(retained));
    let conflicts = js(conflicts);
    let sides = [
        (&into, "project_merge_destination", data, "from_id", &from),
        (&from, "project_merged", left, "into_id", &into),
    ];
    for (project, action, data, key, other) in sides {
        let after = value([
            ("data", data.into_value()),
            (key, js(other.id.as_str())),
            ("moved", moved.clone()),
            ("conflicts", conflicts.clone()),
            ("retained", retained.clone()),
        ]);
        audit(sql, &project.id, action, actor, project.json(), after)?;
    }
    let source = |source: &Entity| {
        value([
            ("id", js(source.id.as_str())),
            ("title", js(source.title.as_str())),
            ("kind", js(source.kind.as_str())),
            ("guidance", js(KEPT_SOURCE)),
        ])
    };
    let retained = value([
        (
            "sources",
            JsValue::Array(private.iter().map(source).collect()),
        ),
        ("references", retained),
    ]);
    Ok(value([
        ("project_id", js(into.id)),
        ("archived_project_id", js(from.id)),
        ("moved", moved),
        ("conflicts", conflicts),
        ("memory_conflicts", JsValue::Array(memory_conflicts)),
        ("retained", retained),
        ("guidance", js(GUIDANCE)),
    ]))
}
