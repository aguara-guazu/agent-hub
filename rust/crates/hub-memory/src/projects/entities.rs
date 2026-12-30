//! Entities, whatever their kind, and the links between them.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::memory::{
    CollectionField, ENTITY_INPUT, ENTITY_PATCH, EntityInput, EntityPatch, FIELDS, ID, INSTANT,
    LINK_INPUT, LinkInput, trimmed,
};
use hub_contracts::schema::{Schema, array, boolean, string as text_schema};
use hub_js::{JsValue, upper};
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use crate::connectors::jira_settings::{effective_site, site_url};
use crate::data::{Data, hash, is_id, js, list, new_id, object, string, to_text, truthy};
use crate::error::Result;
use crate::projects::people::{folded, unify_by_email};
use crate::sql::{exists, flag, json, one, param, text};

#[derive(Clone, Debug, PartialEq)]
pub struct Entity {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub data: Data,
    pub created_at: String,
    pub updated_at: String,
}

impl Entity {
    pub fn from_row(row: &Row) -> Result<Self> {
        Ok(Self {
            id: text(row, "id"),
            kind: text(row, "kind"),
            title: text(row, "title"),
            data: Data::new(row.json("data")?),
            created_at: text(row, "created_at"),
            updated_at: text(row, "updated_at"),
        })
    }

    pub fn json(&self) -> JsValue {
        object([
            ("id", js(self.id.as_str())),
            ("kind", js(self.kind.as_str())),
            ("title", js(self.title.as_str())),
            ("data", self.data.value().clone()),
            ("created_at", js(self.created_at.as_str())),
            ("updated_at", js(self.updated_at.as_str())),
        ])
    }
}

pub fn find(sql: &Transaction<'_>, query: &str, params: &[Param]) -> Result<Vec<Entity>> {
    sql.query(query, params)?
        .iter()
        .map(Entity::from_row)
        .collect()
}

pub fn check_id(id: &str) -> Result<()> {
    ID.parse(Some(&Value::String(id.to_owned())))?;
    Ok(())
}

pub fn require_entity(sql: &Transaction<'_>, id: &str, kind: Option<&str>) -> Result<Entity> {
    check_id(id)?;
    let found = find(sql, "SELECT * FROM entities WHERE id=$1", &[id.into()])?;
    let matching = found
        .into_iter()
        .find(|entity| kind.is_none_or(|kind| entity.kind == kind));
    let missing = || ContractError::new(404, "Entidad inexistente o de otro tipo");
    Ok(matching.ok_or_else(missing)?)
}

/// Refuses the entity when it was merged into another one.
pub fn require_writable(sql: &Transaction<'_>, id: &str, kind: Option<&str>) -> Result<Entity> {
    let entity = require_entity(sql, id, kind)?;
    if let Some(into) = entity
        .data
        .get("merged_into")
        .filter(|into| truthy(Some(into)))
    {
        let into = to_text(into);
        let message = format!("La entidad fue unificada; escribe en into_id={into}");
        return Err(ContractError::new(409, message).into());
    }
    Ok(entity)
}

/// Arguments that name the entity a write works on.
const TARGETS: [&str; 6] = [
    "id",
    "entity_id",
    "project_id",
    "project_ids",
    "from_id",
    "to_id",
];

/// Refuses a write that names an entity merged into another one, even in an operation that checks
/// its arguments with a query of its own.
pub fn check_targets(sql: &Transaction<'_>, raw: Option<&JsValue>) -> Result<()> {
    let mut targets: Vec<String> = Vec::new();
    for key in TARGETS {
        let values = match raw.and_then(|raw| raw.get(key)) {
            Some(JsValue::Array(items)) => items.iter().collect(),
            Some(value) => vec![value],
            None => Vec::new(),
        };
        for id in values.into_iter().filter_map(|value| string(Some(value))) {
            if is_id(&id) && !targets.contains(&id) {
                targets.push(id);
            }
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let merged = one(
        sql,
        "SELECT id,data->>'merged_into' AS into_id FROM entities WHERE id IN (SELECT value FROM \
         json_each($1)) AND data->>'merged_into' IS NOT NULL LIMIT 1",
        &[list(&targets)],
    )?;
    let Some(row) = merged else {
        return Ok(());
    };
    let (id, into) = (text(&row, "id"), text(&row, "into_id"));
    let message = format!("La entidad {id} fue unificada; escribe en into_id={into}");
    Err(ContractError::new(409, message).into())
}

fn check_title(sql: &Transaction<'_>, title: &str, project: Option<&str>) -> Result<()> {
    let projects = sql.query(
        "SELECT e.*,EXISTS(SELECT 1 FROM archived_projects a WHERE a.project_id=e.id) AS archived \
         FROM entities e WHERE kind='project' AND data->>'merged_into' IS NULL AND ($1 IS NULL OR \
         id<>$1)",
        &[project.into()],
    )?;
    let title = folded(title);
    let same = |row: &&Row| folded(&text(row, "title")) == title;
    let matches: Vec<&Row> = projects.iter().filter(same).collect();
    let active: Vec<String> = matches
        .iter()
        .filter(|row| !flag(row, "archived"))
        .map(|row| format!("{} ({})", text(row, "title"), text(row, "id")))
        .collect();
    check(
        matches.is_empty() || !active.is_empty(),
        "Hay un proyecto archivado con ese título. Podés buscarlo en Archivados o crear otro con \
         allow_duplicate:true.",
        409,
    )?;
    let message = format!(
        "Ya existe un proyecto con título equivalente: {}. Reutiliza su id; para asociar la \
         carpeta usa memory_update_entity con data.folders (rutas absolutas, conservando las \
         existentes). Si es otro proyecto, usa allow_duplicate:true.",
        active.join(", ")
    );
    Ok(check(active.is_empty(), &message, 409)?)
}

pub(crate) fn check_jira_key(
    sql: &Transaction<'_>,
    project: Option<&str>,
    data: &Data,
) -> Result<()> {
    let key = data.get("jira_project_key").filter(|key| truthy(Some(key)));
    let Some(key) = key else {
        return Ok(());
    };
    let default = effective_site(sql, None)?;
    let site = data.string("jira_site_url").filter(|site| !site.is_empty());
    let site = site.or_else(|| default.clone());
    let other = one(
        sql,
        "SELECT title FROM entities WHERE kind='project' AND data->>'merged_into' IS NULL AND \
         data->>'jira_project_key'=$1 AND ($2 IS NULL OR id<>$2) AND ($3 IS NULL OR \
         COALESCE(NULLIF(data->>'jira_site_url',''),$4) IS NULL OR \
         COALESCE(NULLIF(data->>'jira_site_url',''),$4)=$3)",
        &[
            param(Some(key)),
            project.into(),
            site.into(),
            default.into(),
        ],
    )?;
    let title = other.as_ref().map(|row| text(row, "title"));
    let message = format!(
        "La clave de Jira {} ya está asignada al proyecto «{}»",
        to_text(key),
        title.as_deref().unwrap_or_default()
    );
    Ok(check(title.is_none(), &message, 409)?)
}

pub fn check_projects<'a>(
    sql: &Transaction<'_>,
    projects: impl IntoIterator<Item = &'a String>,
    writing: bool,
) -> Result<()> {
    for project in distinct(projects) {
        if writing {
            require_writable(sql, project, Some("project"))?;
        } else {
            require_entity(sql, project, Some("project"))?;
        }
    }
    Ok(())
}

pub(crate) fn distinct<'a>(items: impl IntoIterator<Item = &'a String>) -> Vec<&'a String> {
    let mut kept: Vec<&String> = Vec::new();
    for item in items {
        if !kept.contains(&item) {
            kept.push(item);
        }
    }
    kept
}

pub fn check_evidence(sql: &Transaction<'_>, fragments: &[String]) -> Result<()> {
    if fragments.is_empty() {
        return Ok(());
    }
    let query = "SELECT id FROM fragments WHERE id IN (SELECT value FROM json_each($1))";
    let found = sql.query(query, &[list(fragments)])?.len();
    let message = "La evidencia debe referenciar fragmentos existentes";
    Ok(check(found == distinct(fragments).len(), message, 422)?)
}

/// A change of which only the outcome is kept.
pub fn note(
    sql: &Transaction<'_>,
    entity: &str,
    action: &str,
    actor: &str,
    after: JsValue,
) -> Result<()> {
    sql.query(
        "INSERT INTO changes(entity_id,action,actor,after_value) VALUES($1,$2,$3,$4)",
        &[
            entity.into(),
            action.into(),
            actor.into(),
            Param::Json(after),
        ],
    )?;
    Ok(())
}

pub fn audit(
    sql: &Transaction<'_>,
    entity: &str,
    action: &str,
    actor: &str,
    before: JsValue,
    after: JsValue,
) -> Result<()> {
    sql.query(
        "INSERT INTO changes(entity_id,action,actor,before_value,after_value) \
         VALUES($1,$2,$3,$4,$5)",
        &[
            entity.into(),
            action.into(),
            actor.into(),
            Param::Json(before),
            Param::Json(after),
        ],
    )?;
    Ok(())
}

pub(crate) fn attach_projects(
    sql: &Transaction<'_>,
    entity: &str,
    projects: &[String],
    writing: bool,
) -> Result<()> {
    check_projects(sql, projects, writing)?;
    for project in distinct(projects) {
        if entity != project {
            sql.query(
                "INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'project') ON \
                 CONFLICT(from_id,to_id,type) DO NOTHING",
                &[new_id().into(), entity.into(), project.as_str().into()],
            )?;
        }
    }
    Ok(())
}

static EMAIL: LazyLock<Schema> = LazyLock::new(|| text_schema().email());
static REMOTE_PROCESSING: LazyLock<Schema> = LazyLock::new(boolean);
static JIRA_KEY: LazyLock<Schema> = LazyLock::new(|| {
    let message = "La clave de Jira usa mayúsculas, números o _, por ejemplo POC";
    text_schema().refine_with(jira_key, message)
});
/// A folder a project is worked in.
pub(crate) static FOLDER: LazyLock<Schema> = LazyLock::new(|| {
    let folder = text_schema().trim().min(2).max(1000);
    folder.refine_with(absolute, "Cada carpeta debe ser una ruta absoluta")
});
static FOLDERS: LazyLock<Schema> = LazyLock::new(|| array(FOLDER.clone()).max(20));

fn jira_key(key: &Value) -> Result<bool, &'static str> {
    let key = key.as_str().unwrap_or_default().as_bytes();
    let rest = |c: &u8| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_';
    let first = key.first().is_some_and(u8::is_ascii_uppercase);
    Ok(first && key.len() <= 20 && key.iter().all(rest))
}

fn absolute(folder: &Value) -> Result<bool, &'static str> {
    let folder = folder.as_str().unwrap_or_default();
    let separator = |c: Option<&u8>| matches!(c, Some(b'/' | b'\\'));
    let bytes = folder.as_bytes();
    let drive = bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && separator(bytes.get(2));
    let share = folder.strip_prefix(r"\\").is_some_and(|rest| {
        let server = rest.bytes().take_while(|c| !separator(Some(c))).count();
        let share = rest.as_bytes().get(server + 1);
        server > 0 && share.is_some() && !separator(share)
    });
    Ok(folder.starts_with('/') || drive || share)
}

/// Checks the properties with a meaning of their own and writes them in one form.
fn normalize(data: &mut Data) -> Result<()> {
    let given = |data: &Data, key: &str| {
        let value = data.some(key).cloned();
        value.filter(|value| string(Some(value)).as_deref() != Some(""))
    };
    if let Some(instant) = data.some("occurred_at") {
        INSTANT.parse(Some(&instant.to_serde()))?;
    }
    if let Some(email) = given(data, "email") {
        EMAIL.parse(Some(&email.to_serde()))?;
    }
    if let Some(flag) = data.get("remote_processing") {
        REMOTE_PROCESSING.parse(Some(&flag.to_serde()))?;
    }
    if let Some(key) = given(data, "jira_project_key") {
        let key = to_text(&key);
        let key = upper(trimmed(&key)).into_owned();
        data.set("jira_project_key", JIRA_KEY.parse(Some(&key.into()))?);
    }
    if let Some(site) = given(data, "jira_site_url") {
        data.set("jira_site_url", site_url(&site)?);
    }
    if let Some(folders) = data.some("folders") {
        let folders: Vec<String> = parse(&FOLDERS, Some(&folders.to_serde()))?;
        let bare = |folder: &String| match folder.trim_end_matches(['/', '\\']) {
            "" => "/".to_owned(),
            folder => folder.to_owned(),
        };
        let folders: Vec<String> = folders.iter().map(bare).collect();
        let folders: Vec<&String> = distinct(&folders);
        data.set("folders", folders.into_iter().cloned().collect::<Vec<_>>());
    }
    Ok(())
}

fn fields(value: Option<&JsValue>) -> Result<Vec<CollectionField>> {
    let value = value.filter(|value| **value != JsValue::Null);
    let value = value.map_or_else(|| Value::Array(Vec::new()), JsValue::to_serde);
    Ok(parse(&FIELDS, Some(&value))?)
}

fn fields_value(fields: &[CollectionField]) -> JsValue {
    let field = |field: &CollectionField| {
        object([
            ("key", js(field.key.as_str())),
            ("label", js(field.label.as_str())),
            ("type", js(field.field_type.as_str())),
            ("required", js(field.required)),
        ])
    };
    JsValue::Array(fields.iter().map(field).collect())
}

fn check_company(sql: &Transaction<'_>, data: &Data) -> Result<Option<String>> {
    let company = data.get("company_id").filter(|id| truthy(Some(id)));
    let company = company.map(to_text);
    if let Some(company) = &company {
        require_entity(sql, company, Some("company"))?;
    }
    Ok(company)
}

fn link_company(sql: &Transaction<'_>, project: &str, company: Option<String>) -> Result<()> {
    if let Some(company) = company {
        sql.query(
            "INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'company')",
            &[new_id().into(), project.into(), company.into()],
        )?;
    }
    Ok(())
}

fn returned(row: Option<Row>) -> Result<Row> {
    Ok(row.ok_or_else(|| hub_store::Error::rejected("empty_returning"))?)
}

pub fn create(sql: &Transaction<'_>, raw: Option<&Value>, actor: &str) -> Result<Entity> {
    let input: EntityInput = parse(&ENTITY_INPUT, raw)?;
    let kind = js(serde_json::to_value(input.kind).unwrap_or_default());
    let kind = to_text(&kind);
    let mut data = Data::from(&input.data);
    normalize(&mut data)?;
    if kind == "collection" {
        let fields = fields(data.get("fields"))?;
        data.put("fields".into(), fields_value(&fields));
        data.set("schema_version", 1);
    }
    let mut company = None;
    if kind == "project" {
        company = check_company(sql, &data)?;
        if !input.allow_duplicate {
            check_title(sql, &input.title, None)?;
        }
        check_jira_key(sql, None, &data)?;
    }
    let row = one(
        sql,
        "INSERT INTO entities(id,kind,title,data) VALUES($1,$2,$3,$4) RETURNING *",
        &[
            new_id().into(),
            kind.into(),
            input.title.into(),
            (&data).into(),
        ],
    )?;
    let entity = Entity::from_row(&returned(row)?)?;
    attach_projects(sql, &entity.id, &input.project_ids, true)?;
    link_company(sql, &entity.id, company)?;
    let mut after = Data::new(Some(&entity.json()));
    if let Some(reason) = input.assigned_project_override {
        after.set("assigned_project_override", reason);
    }
    let after = after.into_value();
    audit(sql, &entity.id, "created", actor, JsValue::Null, after)?;
    Ok(entity)
}

/// The fields of a collection only grow, so that its records stay valid.
fn evolve(sql: &Transaction<'_>, old: &Entity, data: &mut Data) -> Result<()> {
    let next = fields(data.get("fields"))?;
    let existing = fields(old.data.get("fields"))?;
    for field in &existing {
        let kept = next.iter().any(|other| {
            other.key == field.key
                && other.field_type == field.field_type
                && other.required == field.required
        });
        let message = "No se pueden quitar o cambiar campos existentes; creá un campo nuevo";
        check(kept, message, 422)?;
    }
    let query = "SELECT id FROM collection_records WHERE collection_id=$1 LIMIT 1";
    if exists(sql, query, &[old.id.as_str().into()])? {
        let known = |field: &CollectionField| existing.iter().any(|other| other.key == field.key);
        let optional = next.iter().all(|field| !field.required || known(field));
        let message = "Los campos nuevos deben ser opcionales cuando hay registros";
        check(optional, message, 422)?;
    }
    let (next, existing) = (fields_value(&next), fields_value(&existing));
    let version = match old.data.some("schema_version") {
        Some(JsValue::Number(version)) => *version,
        Some(other) => to_text(other).parse().unwrap_or(f64::NAN),
        None => 1.0,
    };
    let changed = hash(&next) != hash(&existing);
    data.put("fields".into(), next);
    let version = version + f64::from(u8::from(changed));
    data.put("schema_version".into(), JsValue::Number(version));
    Ok(())
}

pub fn update(sql: &Transaction<'_>, id: &str, raw: Option<&Value>, actor: &str) -> Result<Entity> {
    let input: EntityPatch = parse(&ENTITY_PATCH, raw)?;
    let old = require_writable(sql, id, None)?;
    let patch = input.data.as_ref().map(Data::from);
    let patched = |key: &str| patch.as_ref().is_some_and(|patch| patch.get(key).is_some());
    let project = old.kind == "project";
    if let Some(title) = input.title.as_ref().filter(|_| project)
        && !input.allow_duplicate.unwrap_or(false)
    {
        check_title(sql, title, Some(id))?;
    }
    if let Some(expected) = &input.expected_updated_at {
        let message = "La entidad cambió; recargá antes de guardar";
        check(old.updated_at == *expected, message, 409)?;
    }
    let mut data = old.data.clone();
    if let Some(patch) = &patch {
        data.assign(patch.value());
    }
    normalize(&mut data)?;
    if old.kind == "collection" {
        evolve(sql, &old, &mut data)?;
    }
    let mut company = None;
    if project {
        company = check_company(sql, &data)?;
        check_jira_key(sql, Some(id), &data)?;
    }
    if input.title.is_some() {
        data.set("manual_title", true);
    }
    let email = old.kind == "person" && patched("email");
    if email {
        let known = data.truthy("email");
        data.set("manual_email", true);
        data.set("email_status", if known { "verified" } else { "missing" });
        data.set("email_source", "manual");
    }
    let title = input.title.as_ref().unwrap_or(&old.title);
    let row = one(
        sql,
        "UPDATE entities SET title=$2,data=$3,updated_at=clock_timestamp() WHERE id=$1 RETURNING *",
        &[id.into(), title.as_str().into(), (&data).into()],
    )?;
    let mut entity = Entity::from_row(&returned(row)?)?;
    if email && data.truthy("email") && data.get("email") != old.data.get("email") {
        // The email may already be of another profile: with a compatible name it is the same person.
        let unified = unify_by_email(sql, id, actor, "manual_email", false)?;
        if unified.person_id != id {
            entity = require_entity(sql, &unified.person_id, None)?;
        }
    }
    if project && patched("company_id") {
        let query = "DELETE FROM links WHERE from_id=$1 AND type='company'";
        sql.query(query, &[id.into()])?;
        link_company(sql, id, company)?;
    }
    audit(sql, id, "updated", actor, old.json(), entity.json())?;
    Ok(entity)
}

/// The facts taken from a source follow it into the project. The link records where it came from,
/// so that taking the source out takes them out too.
pub fn inherit_projects(sql: &Transaction<'_>, source: &str, project: &str) -> Result<()> {
    const PROPOSALS: [&str; 3] = ["identity_match", "person_duplicate", "project_match"];
    sql.query(
        "INSERT INTO links(id,from_id,to_id,type,data) SELECT gen_random_uuid(),d.from_id,$2,\
         'project',json_object('inherited_from',$1) FROM links d JOIN entities fact ON \
         fact.id=d.from_id AND fact.kind='fact' AND COALESCE(fact.data->>'category','') NOT IN \
         (SELECT value FROM json_each($3)) WHERE d.to_id=$1 AND d.type='derived_from' AND \
         EXISTS(SELECT 1 FROM evidence ev JOIN fragment_projects fp ON \
         fp.fragment_id=ev.fragment_id WHERE ev.entity_id=fact.id AND fp.project_id=$2) ON \
         CONFLICT(from_id,to_id,type) DO NOTHING",
        &[source.into(), project.into(), list(PROPOSALS)],
    )?;
    Ok(())
}

pub fn link(sql: &Transaction<'_>, raw: Option<&Value>, actor: &str) -> Result<JsValue> {
    let value = LINK_INPUT.parse(raw)?;
    let input: LinkInput =
        serde_json::from_value(value.clone()).map_err(|_| ContractError::internal())?;
    let (from, to) = (input.from_id.as_str(), input.to_id.as_str());
    require_writable(sql, from, None)?;
    require_writable(sql, to, None)?;
    let project = input.link_type == "project";
    if project {
        require_entity(sql, to, Some("project"))?;
    }
    check_evidence(sql, &input.evidence_ids)?;
    let row = one(
        sql,
        "INSERT INTO links(id,from_id,to_id,type,data) VALUES($1,$2,$3,$4,$5) ON \
         CONFLICT(from_id,to_id,type) DO UPDATE SET data=excluded.data RETURNING *",
        &[
            new_id().into(),
            from.into(),
            to.into(),
            input.link_type.as_str().into(),
            (&Data::from(&input.data)).into(),
        ],
    )?;
    let row = returned(row)?;
    for fragment in &input.evidence_ids {
        sql.query(
            "INSERT INTO link_evidence VALUES($1,$2) ON CONFLICT DO NOTHING",
            &[text(&row, "id").into(), fragment.as_str().into()],
        )?;
    }
    if project {
        // Fragments assigned one by one keep their projects.
        sql.query(
            "INSERT INTO fragment_projects(fragment_id,project_id) SELECT f.id,$2 FROM fragments f \
             JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE \
             s.entity_id=$1 AND NOT COALESCE((f.metadata->>'explicit_projects') IN (1,'true'),0) \
             ON CONFLICT DO NOTHING",
            &[from.into(), to.into()],
        )?;
        inherit_projects(sql, from, to)?;
        sql.query(
            "UPDATE entities SET data=jsonb_merge(data,'{\"review_state\":\"superseded\"}'),\
             updated_at=now() WHERE kind='fact' AND data->>'category'='project_match' AND \
             data->>'source_entity_id'=$1 AND data->>'review_state'='pending'",
            &[from.into()],
        )?;
    }
    audit(
        sql,
        from,
        "linked",
        actor,
        JsValue::Null,
        JsValue::from(&value),
    )?;
    json(&row)
}

pub fn unlink(sql: &Transaction<'_>, id: &str, actor: &str) -> Result<JsValue> {
    check_id(id)?;
    let removed = one(
        sql,
        "DELETE FROM links WHERE id=$1 RETURNING *",
        &[id.into()],
    )?;
    let missing = || ContractError::new(404, "Relación inexistente");
    let row = removed.ok_or_else(missing)?;
    let (from, to) = (text(&row, "from_id"), text(&row, "to_id"));
    if row.text("type") == Some("project") {
        let ends = [Param::from(from.as_str()), Param::from(to.as_str())];
        sql.query(
            "DELETE FROM fragment_projects WHERE project_id=$2 AND fragment_id IN (SELECT f.id \
             FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON \
             s.id=v.source_id WHERE s.entity_id=$1)",
            &ends,
        )?;
        sql.query(
            "DELETE FROM links WHERE to_id=$2 AND type='project' AND data->>'inherited_from'=$1",
            &ends,
        )?;
    }
    audit(sql, &from, "unlinked", actor, json(&row)?, JsValue::Null)?;
    Ok(object([("deleted", js(true))]))
}
