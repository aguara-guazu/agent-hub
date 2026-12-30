//! What an archived project hides, and the explicit reads that see it again.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::schema::{self, Schema, number, one_of};
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use crate::data::{Data, is_id, js, list, object, string, truthy};
use crate::error::Result;
use crate::projects::entities::check_id;
use crate::sql::{count, exists, json, one, param, text, texts};
use crate::{Call, Scope};

static STATE: LazyLock<Schema> = LazyLock::new(|| one_of(&["active", "archived"]));

/// Conditions on the column that holds the id. `column` is always text of this program.
impl Scope {
    /// The scope is written into the statement: it was checked to be a UUID.
    fn or_selected(&self, condition: String, selected: impl FnOnce(&str) -> String) -> String {
        match &self.0 {
            Some(project) => format!("({condition} OR {})", selected(&format!("'{project}'"))),
            None => condition,
        }
    }

    pub fn project(&self, column: &str) -> String {
        let active = format!(
            "({column} IS NULL OR {column} NOT IN (SELECT project_id FROM archived_projects))"
        );
        self.or_selected(active, |project| format!("{column}={project}"))
    }

    pub fn entity(&self, column: &str) -> String {
        // The index holds the entities whose projects are all archived; without it, listings and
        // counts would look at the links of every row.
        let active = format!("{column} NOT IN (SELECT id FROM archived_entity_index)");
        self.or_selected(active, |project| {
            format!(
                "{column}={project} OR EXISTS(SELECT 1 FROM links va WHERE va.from_id={column} \
                 AND va.type='project' AND va.to_id={project})"
            )
        })
    }

    pub fn fragment(&self, column: &str) -> String {
        self.or_selected(format!("NOT {}", hidden_fragment(column)), |project| {
            format!(
                "EXISTS(SELECT 1 FROM fragment_projects va WHERE va.fragment_id={column} AND \
                 va.project_id={project})"
            )
        })
    }

    /// Whether a version has fragments this read does not see, and so an original that would show
    /// them.
    pub fn hides_part_of(&self, version: &str) -> String {
        let outside = self.0.as_ref().map(|project| {
            format!(
                " AND NOT EXISTS(SELECT 1 FROM fragment_projects fp WHERE fp.fragment_id=hf.id \
                 AND fp.project_id='{project}')"
            )
        });
        format!(
            "EXISTS(SELECT 1 FROM fragments hf WHERE hf.version_id={version} AND {}{})",
            hidden_fragment("hf.id"),
            outside.unwrap_or_default()
        )
    }
}

fn hidden_fragment(column: &str) -> String {
    format!(
        "(EXISTS(SELECT 1 FROM fragment_projects av WHERE av.fragment_id={column} \
         AND av.project_id IN (SELECT project_id FROM archived_projects)) \
         AND NOT EXISTS(SELECT 1 FROM fragment_projects act WHERE act.fragment_id={column} \
         AND act.project_id NOT IN (SELECT project_id FROM archived_projects)))"
    )
}

pub fn is_archived(sql: &Transaction<'_>, project: &str) -> Result<bool> {
    let query = "SELECT 1 FROM archived_projects WHERE project_id=$1";
    exists(sql, query, &[project.into()])
}

/// Entities whose source has fragments the read does not see keep only what describes them.
pub fn without_hidden_parts(
    sql: &Transaction<'_>,
    scope: &Scope,
    entities: &mut [JsValue],
) -> Result<()> {
    const KEPT: [&str; 4] = ["provider", "occurred_at", "timezone", "mime_type"];
    if entities.is_empty() {
        return Ok(());
    }
    let ids = entities
        .iter()
        .filter_map(|entity| string(entity.get("id")));
    let query = format!(
        "SELECT s.entity_id FROM sources s WHERE s.entity_id IN (SELECT value FROM json_each($1)) \
         AND {}",
        scope.hides_part_of("s.current_version_id")
    );
    let mixed = texts(&sql.query(&query, &[list(ids)])?, "entity_id");
    for entity in entities {
        if string(entity.get("id")).is_some_and(|id| mixed.contains(&id)) {
            let data = Data::new(entity.get("data"));
            let kept = KEPT
                .iter()
                .filter_map(|key| Some((*key, data.get(key)?.clone())));
            let mut visible = Data::default();
            kept.for_each(|(key, value)| visible.put(key.into(), value));
            let mut row = Data::new(Some(entity));
            row.put("data".into(), visible.into_value());
            *entity = row.into_value();
        }
    }
    Ok(())
}

/// Archived project of what a link of the interface points at: a note, a task, a source version or
/// a fragment.
fn linked_project(sql: &Transaction<'_>, operation: &str, args: &Args) -> Result<Option<String>> {
    let (linked, value) = if let Some(entity) = args.entity(operation) {
        let query = "SELECT l.to_id AS project_id FROM links l JOIN archived_only_entities h ON \
                   h.id=l.from_id WHERE l.type='project' AND l.from_id=$1";
        (query, entity.into())
    } else if let Some(version) = args.string("version_id") {
        let query = "SELECT l.to_id AS project_id FROM versions v JOIN sources s ON s.id=v.source_id \
                   JOIN archived_only_entities h ON h.id=s.entity_id JOIN links l ON l.from_id=h.id \
                   AND l.type='project' WHERE v.id=$1";
        (query, version.into())
    } else if let Some(fragment) = args.string("fragment_id") {
        let query = "SELECT fp.project_id FROM fragment_projects fp JOIN archived_only_fragments h \
                   ON h.id=fp.fragment_id WHERE fp.fragment_id=$1";
        (query, fragment.into())
    } else if operation == "get_task" {
        let query = "SELECT project_id FROM tasks WHERE id=$1";
        (query, param(args.get("id")))
    } else {
        return Ok(None);
    };
    let query = format!(
        "SELECT a.project_id FROM archived_projects a JOIN ({linked}) linked ON \
         linked.project_id=a.project_id ORDER BY a.project_id LIMIT 1"
    );
    let rows = sql.query(&query, &[value])?;
    Ok(rows
        .first()
        .and_then(|row| row.text("project_id"))
        .map(str::to_owned))
}

/// The arguments of a read, without the two that choose its scope.
struct Args(JsValue);

impl Args {
    fn get(&self, key: &str) -> Option<&JsValue> {
        self.0.get(key).filter(|value| **value != JsValue::Null)
    }

    fn string(&self, key: &str) -> Option<String> {
        string(self.0.get(key))
    }

    fn entity(&self, operation: &str) -> Option<String> {
        let own = || self.get("id").filter(|_| operation == "get_entity");
        let named = self.get("entity_id").or_else(|| self.get("collection_id"));
        string(named.or_else(own))
    }

    /// Refuses what the scope does not see, with the words of something that does not exist.
    fn check_visible(&self, sql: &Transaction<'_>, operation: &str, scope: &Scope) -> Result<()> {
        if let Some(entity) = self.entity(operation) {
            let query = format!(
                "SELECT 1 FROM entities e WHERE e.id=$1 AND {}",
                scope.entity("e.id")
            );
            let found = exists(sql, &query, &[entity.into()])?;
            check(found, "Entidad inexistente", 404)?;
        }
        if let Some(project) = self.string("project_id") {
            let query = format!(
                "SELECT 1 FROM entities p WHERE p.id=$1 AND {}",
                scope.project("p.id")
            );
            let found = exists(sql, &query, &[project.into()])?;
            check(found, "Proyecto inexistente", 404)?;
        }
        let run = self.string("run_id");
        if run.is_some() || self.string("schedule_id").is_some() {
            let schedule = match run {
                Some(_) => "(SELECT schedule_id FROM schedule_runs WHERE id=$1)",
                None => "$1",
            };
            let query = format!(
                "SELECT 1 FROM schedules s WHERE s.id={schedule} AND {}",
                scope.project("s.project_id")
            );
            let value = self.get("run_id").or_else(|| self.get("schedule_id"));
            let found = exists(sql, &query, &[param(value)])?;
            check(found, "Programación inexistente", 404)?;
        }
        if operation == "get_task" {
            let query = format!(
                "SELECT 1 FROM tasks t WHERE t.id=$1 AND {}",
                scope.project("t.project_id")
            );
            let found = exists(sql, &query, &[param(self.get("id"))])?;
            check(found, "Tarea inexistente", 404)?;
        }
        if let Some(version) = self.string("version_id") {
            let query = format!(
                "SELECT v.id FROM versions v JOIN sources s ON s.id=v.source_id WHERE v.id=$1 AND \
                 {} AND ($2<>'get_file' OR NOT EXISTS (SELECT 1 FROM fragments f WHERE \
                 f.version_id=v.id AND NOT ({})))",
                scope.entity("s.entity_id"),
                scope.fragment("f.id")
            );
            let found = exists(sql, &query, &[version.into(), operation.into()])?;
            check(found, "Versión inexistente", 404)?;
        }
        Ok(())
    }
}

/// The own properties JavaScript copies out of any JSON value.
fn properties(raw: Option<JsValue>) -> Vec<(hub_js::JsString, JsValue)> {
    let indexed = |items: Vec<JsValue>| {
        let named = |(index, item): (usize, JsValue)| (index.to_string().as_str().into(), item);
        items.into_iter().enumerate().map(named).collect()
    };
    match raw {
        Some(JsValue::Object(entries)) => entries,
        Some(JsValue::Array(items)) => indexed(items),
        Some(JsValue::String(text)) => {
            let unit = |unit: &u16| JsValue::String(hub_js::JsString::from_units(vec![*unit]));
            indexed(text.units().iter().map(unit).collect())
        }
        _ => Vec::new(),
    }
}

/// Resolves which archived project `call` may see. The person opens one by naming it or anything
/// inside it; an agent has to ask for the archived state as well.
pub fn read_scope(sql: &Transaction<'_>, mut call: Call) -> Result<Call> {
    let operation = call.operation.as_str();
    let owner = call.caller.is_owner();
    let (mut state, mut selected) = (None, None);
    let mut entries = properties(call.raw.take());
    entries.retain(|(key, value)| match key.to_string_lossy().as_str() {
        "project_state" => {
            state = Some(value.clone());
            false
        }
        "archive_project_id" => {
            selected = Some(value.clone());
            false
        }
        _ => true,
    });
    let state: String = match state {
        Some(state) => parse(&STATE, Some(&state.to_serde()))?,
        None => "active".to_owned(),
    };
    let archived = state == "archived";
    let args = Args(JsValue::Object(entries));

    let projects = string(args.get("kind")).as_deref() == Some("project");
    if operation == "list_entities" && projects && !truthy(args.get("project_id")) {
        let mut entries = properties(Some(args.0));
        entries.push((
            "project_state".into(),
            JsValue::String(state.as_str().into()),
        ));
        call.raw = Some(JsValue::Object(entries));
        return Ok(call);
    }

    let own = || args.get("id").filter(|_| operation == "get_entity");
    let named = selected.as_ref().filter(|value| **value != JsValue::Null);
    let target = string(named.or_else(|| args.get("project_id")).or_else(own));
    let mut scope = match target.filter(|target| is_id(target)) {
        Some(target) if is_archived(sql, &target)? => Some(target),
        _ => None,
    };
    if owner && scope.is_none() && !truthy(selected.as_ref()) {
        scope = linked_project(sql, operation, &args)?;
    }
    if archived {
        check(scope.is_some(), "Elegí un proyecto archivado", 404)?;
    } else if !owner {
        check(scope.is_none(), "Proyecto inexistente", 404)?;
    }
    call.scope = Scope(scope);
    args.check_visible(sql, operation, &call.scope)?;
    call.raw = Some(args.0);
    Ok(call)
}

static ARCHIVE_INPUT: LazyLock<Schema> = LazyLock::new(|| {
    schema::object(vec![
        ("state", one_of(&["active", "archived"])),
        ("version", number().int().min(0)),
    ])
    .strict()
});

/// Archives a project or brings it back. The second value tells whether that changed anything.
pub fn set_archived(
    sql: &Transaction<'_>,
    project: &str,
    raw: Option<&Value>,
) -> Result<(JsValue, bool)> {
    let input = ARCHIVE_INPUT.parse(raw)?;
    let state = input
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let version = input.get("version").and_then(Value::as_f64);
    check_id(project)?;
    let found = one(
        sql,
        "SELECT e.data->>'merged_into' AS merged,a.archived_at,a.resumed_at,coalesce(a.version,0) \
         AS version FROM entities e LEFT JOIN project_archive_state a ON a.project_id=e.id WHERE \
         e.id=$1 AND e.kind='project'",
        &[project.into()],
    )?;
    let Some(row) = found else {
        return Err(ContractError::new(404, "Proyecto inexistente").into());
    };
    let answer = |row: &Row| -> Result<JsValue> {
        let row = json(row)?;
        let column = |name: &str| row.get(name).cloned().unwrap_or(JsValue::Null);
        Ok(object([
            ("state", js(state)),
            ("version", column("version")),
            ("archived_at", column("archived_at")),
            ("resumed_at", column("resumed_at")),
        ]))
    };
    let merged = !text(&row, "merged").is_empty();
    check(!merged, "Este proyecto fue unificado", 409)?;
    if row.text("archived_at").is_some() == (state == "archived") {
        return Ok((answer(&row)?, false));
    }
    let message = "El seguimiento del proyecto cambió. Recargá la ficha.";
    check(row.number("version") == version, message, 409)?;
    let saved = one(
        sql,
        "INSERT INTO project_archive_state(project_id,archived_at,resumed_at,version) \
         VALUES($1,CASE WHEN $2='archived' THEN now() END,CASE WHEN $2='active' THEN now() END,1) \
         ON CONFLICT(project_id) DO UPDATE SET archived_at=excluded.archived_at,\
         resumed_at=coalesce(excluded.resumed_at,project_archive_state.resumed_at),\
         version=project_archive_state.version+1 RETURNING version,archived_at,resumed_at",
        &[project.into(), state.into()],
    )?;
    let saved = saved.ok_or_else(|| hub_store::Error::rejected("empty_returning"))?;
    let after = object([
        ("state", js(state)),
        ("version", JsValue::Number(count(Some(&saved), "version"))),
    ]);
    sql.query(
        "INSERT INTO changes(entity_id,action,actor,after_value) VALUES($1,$2,$3,$4)",
        &[
            project.into(),
            format!("project.{state}").into(),
            "owner".into(),
            Param::Json(after),
        ],
    )?;
    Ok((answer(&saved)?, true))
}
