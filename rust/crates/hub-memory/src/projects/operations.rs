//! The tools of the projects.

use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::{
    ENTITY_INPUT, ENTITY_PATCH, IMPORT_INPUT, KINDS, LINK_INPUT, RECORD_INPUT, id,
};
use hub_contracts::schema::{Schema, any, array, boolean, number, object, one_of, record, string};
use hub_js::JsValue;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::ai::Infer;
use crate::data::{js, new_id, object as value};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::module::{Call, Job, JobEnd, JobFailure, JobRun, Module, Operation, Reply};
use crate::presence::{project_for_agent, shared_without_folder};
use crate::projects::deletion::Farewell;
use crate::projects::entities::{check_projects, link, require_entity, unlink};
use crate::projects::index;
use crate::projects::people::merge_people;
use crate::projects::{evidence, listing, records};
use crate::sql::text;
use crate::store::Store;
use crate::{AgentContext, Caller};

/// Sources whose project can be inferred.
const INFERRED_KINDS: [&str; 2] = ["meeting", "document"];
/// Kinds whose text is imported, so that it has versions and quotes.
const WRITTEN_KINDS: [&str; 5] = ["note", "document", "meeting", "message", "issue"];

fn paged(mut fields: Vec<(&'static str, Schema)>) -> Schema {
    fields.extend([
        ("limit", number().int().min(1).max(200).default(50)),
        ("offset", number().int().min(0).default(0)),
    ]);
    object(fields).strict()
}

static ONLY_ID: LazyLock<Schema> = LazyLock::new(|| object(vec![("id", id())]).strict());
static LIST_ENTITIES: LazyLock<Schema> = LazyLock::new(|| {
    paged(vec![
        ("kind", one_of(&KINDS).optional()),
        ("project_state", one_of(&["active", "archived"]).optional()),
        ("project_id", id().optional()),
        ("query", string().max(500).optional()),
        ("unassigned", boolean().optional()),
        ("include", array(one_of(&["summary"])).max(1).optional()),
    ])
});
static UPDATE_ENTITY: LazyLock<Schema> =
    LazyLock::new(|| ENTITY_PATCH.clone().extend(vec![("id", id())]));
static GET_EVIDENCE: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("fragment_id", id())]).strict());
static LIST_VERSIONS: LazyLock<Schema> = LazyLock::new(|| paged(vec![("entity_id", id())]));
static MERGE_PEOPLE: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("from_id", id()), ("into_id", id())]).strict());
static ADD_RECORD: LazyLock<Schema> =
    LazyLock::new(|| RECORD_INPUT.clone().extend(vec![("collection_id", id())]));
static UPDATE_RECORD: LazyLock<Schema> = LazyLock::new(|| {
    let evidence = array(id()).max(100).optional();
    RECORD_INPUT
        .clone()
        .extend(vec![("id", id()), ("evidence_ids", evidence)])
});
static LIST_RECORDS: LazyLock<Schema> = LazyLock::new(|| {
    paged(vec![
        ("collection_id", id()),
        ("filter", record(any()).default(json!({}))),
    ])
});
static INFER_PROJECTS: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("entity_id", id().optional())]).strict());

const OPERATIONS: &[Operation] = &[
    Operation::read("list_entities")
        .input(&LIST_ENTITIES)
        .scoped(),
    Operation::read("get_entity").input(&ONLY_ID).scoped(),
    Operation::write("create_entity").input(&ENTITY_INPUT),
    Operation::write("update_entity").input(&UPDATE_ENTITY),
    Operation::write("delete_entity").input(&ONLY_ID),
    Operation::write("import_source").input(&IMPORT_INPUT),
    Operation::read("get_evidence")
        .input(&GET_EVIDENCE)
        .scoped(),
    Operation::read("list_versions")
        .input(&LIST_VERSIONS)
        .scoped(),
    Operation::write("link_entities").input(&LINK_INPUT),
    Operation::write("unlink_entities").input(&ONLY_ID),
    Operation::write("merge_people")
        .input(&MERGE_PEOPLE)
        .wakes_jobs(),
    Operation::write("add_record").input(&ADD_RECORD),
    Operation::write("update_record").input(&UPDATE_RECORD),
    Operation::read("list_records")
        .input(&LIST_RECORDS)
        .scoped(),
    Operation::write("infer_projects").input(&INFER_PROJECTS),
];

pub struct Projects {
    store: Store,
    others: Arc<dyn Farewell>,
    infer: Arc<dyn Infer>,
}

#[derive(Deserialize)]
struct Page {
    limit: i64,
    offset: i64,
}

/// `input` without `key`, for the function that validates the rest again.
fn take(input: &Value, key: &str) -> (String, Value) {
    let mut rest = input.as_object().cloned().unwrap_or_default();
    let taken = rest.shift_remove(key);
    let taken = taken.as_ref().and_then(Value::as_str).map(str::to_owned);
    (taken.unwrap_or_default(), Value::Object(rest))
}

fn typed<T: serde::de::DeserializeOwned>(input: &Value) -> Result<T, ContractError> {
    serde_json::from_value(input.clone()).map_err(|_| ContractError::internal())
}

impl Projects {
    pub fn new(store: Store, others: Arc<dyn Farewell>, infer: Arc<dyn Infer>) -> Self {
        Self {
            store,
            others,
            infer,
        }
    }

    /// An agent keeps to the project it is in unless the person asked for another one.
    async fn check_new_project(&self, agent: AgentContext) -> Result<()> {
        let work = move |sql: &hub_store::Transaction<'_>| {
            if let Some(project) = project_for_agent(sql, &agent)? {
                let kind = match project.shared {
                    true => "el proyecto compartido",
                    false => "el proyecto",
                };
                let message = format!(
                    "Esta sesión ya trabaja en {kind} «{}» ({}). Usa ese project_id; si la persona \
                     pidió crear otro proyecto, repite la llamada con assigned_project_override y \
                     su motivo.",
                    project.title, project.id
                );
                check(false, &message, 409)?;
            }
            let homeless = shared_without_folder(sql)?;
            let names = homeless
                .iter()
                .map(|(id, title)| format!("«{title}» ({id})"));
            let message = format!(
                "Hay proyectos compartidos sin carpeta local: {}. Asocia la carpeta antes de crear \
                 otro proyecto; si la persona pidió uno distinto, usa assigned_project_override y \
                 su motivo.",
                names.collect::<Vec<_>>().join(", ")
            );
            Ok(check(homeless.is_empty(), &message, 409)?)
        };
        self.store.read(work).await
    }

    async fn create(&self, input: &Value, caller: &Caller) -> Result<JsValue> {
        let kind = input["kind"].as_str().unwrap_or_default();
        if kind == "project"
            && input["assigned_project_override"].is_null()
            && let Some(agent) = &caller.agent
        {
            self.check_new_project(agent.clone()).await?;
        }
        if !WRITTEN_KINDS.contains(&kind) {
            let created = self.store.create(Some(input), &caller.actor).await?;
            return Ok(created.json());
        }
        let body = Some(&input["data"]["text"]).filter(|body| !body.is_null());
        let import = json!({
            "kind": kind,
            "title": input["title"],
            "text": body.unwrap_or(&input["title"]),
            "external_id": format!("manual:{}", new_id()),
            "metadata": input["data"],
            "project_ids": input["project_ids"],
        });
        let imported = self.store.ingest(Some(&import), &caller.actor, false);
        let entity = imported.await?.entity_id;
        let read = self
            .store
            .read(move |sql| require_entity(sql, &entity, None));
        Ok(read.await?.json())
    }

    async fn import(&self, input: Value, actor: &str) -> Result<JsValue> {
        #[derive(Deserialize)]
        struct Named {
            #[serde(default)]
            project_ids: Vec<String>,
        }
        let fragments: Vec<Named> = typed(&input["fragments"])?;
        let named = move |sql: &hub_store::Transaction<'_>| {
            for fragment in &fragments {
                check_projects(sql, &fragment.project_ids, true)?;
            }
            Ok(())
        };
        self.store.read(named).await?;
        let imported = self.store.ingest(Some(&input), actor, false).await?;
        Ok(imported.json())
    }

    async fn infer(&self, entity: Option<String>) -> Result<JsValue> {
        let work = move |sql: &hub_store::Transaction<'_>| {
            if let Some(entity) = &entity {
                require_entity(sql, entity, None)?;
            }
            let rows = sql.query(
                "SELECT s.current_version_id FROM sources s JOIN entities e ON e.id=s.entity_id \
                 WHERE s.status='active' AND s.current_version_id IS NOT NULL AND ($1 IS NULL OR \
                 s.entity_id=$1) AND e.kind IN (SELECT value FROM json_each($2)) AND \
                 COALESCE(e.data->>'project_decision','')<>'none' AND NOT EXISTS(SELECT 1 FROM \
                 links l WHERE l.from_id=e.id AND l.type='project')",
                &[entity.into(), crate::data::list(INFERRED_KINDS)],
            )?;
            for row in &rows {
                let version = text(row, "current_version_id");
                let payload = value([
                    ("version_id", js(version.as_str())),
                    ("projects_only", js(true)),
                ]);
                enqueue(sql, "process", payload, &format!("projects:{version}"))?;
            }
            Ok(rows.len())
        };
        let queued = crate::sql::write(&self.store.context.db, work).await?;
        self.store.context.signals.wake_jobs();
        Ok(value([("queued", js(queued))]))
    }

    async fn run(&self, call: Call) -> Result<JsValue> {
        let Call {
            operation,
            input,
            caller,
            scope,
            ..
        } = call;
        let actor = caller.actor.clone();
        let named = |key: &str| input[key].as_str().unwrap_or_default().to_owned();
        let store = &self.store;
        match operation.as_str() {
            "list_entities" => {
                let input = typed(&input)?;
                store
                    .read(move |sql| listing::list(sql, &input, &scope))
                    .await
            }
            "get_entity" => {
                let id = named("id");
                store
                    .read(move |sql| listing::detail(sql, &id, Some(&scope)))
                    .await
            }
            "create_entity" => self.create(&input, &caller).await,
            "update_entity" => {
                let (id, patch) = take(&input, "id");
                Ok(store.update(&id, Some(&patch), &actor).await?.json())
            }
            "delete_entity" => {
                let id = named("id");
                self.others.before(&id).await?;
                store.delete(&id, self.others.clone()).await?;
                Ok(value([
                    ("deleted", js(true)),
                    ("backups_preserved", js(true)),
                ]))
            }
            "import_source" => self.import(input, &actor).await,
            "get_evidence" => {
                let id = named("fragment_id");
                store
                    .read(move |sql| evidence::evidence(sql, &id, &scope))
                    .await
            }
            "list_versions" => {
                let (id, page) = (named("entity_id"), typed::<Page>(&input)?);
                store
                    .read(move |sql| evidence::versions(sql, &id, page.limit, page.offset, &scope))
                    .await
            }
            "link_entities" => {
                store
                    .change(move |sql| link(sql, Some(&input), &actor))
                    .await
            }
            "unlink_entities" => {
                let id = named("id");
                store.change(move |sql| unlink(sql, &id, &actor)).await
            }
            "merge_people" => {
                let (from, into) = (named("from_id"), named("into_id"));
                let merged = value([
                    ("merged", js(true)),
                    ("person_id", js(into.as_str())),
                    ("from_id", js(from.as_str())),
                ]);
                store
                    .change(move |sql| merge_people(sql, &from, &into, &actor, "manual"))
                    .await?;
                Ok(merged)
            }
            "add_record" => {
                let (collection, row) = take(&input, "collection_id");
                store
                    .change(move |sql| records::add(sql, &collection, Some(&row), &actor))
                    .await
            }
            "update_record" => {
                let (record, row) = take(&input, "id");
                store
                    .change(move |sql| records::update(sql, &record, Some(&row), &actor))
                    .await
            }
            "list_records" => {
                let (id, page) = (named("collection_id"), typed::<Page>(&input)?);
                let filter = JsValue::from(&input["filter"]);
                store
                    .read(move |sql| records::list(sql, &id, page.limit, page.offset, filter))
                    .await
            }
            "infer_projects" => {
                let entity: Map<String, Value> = typed(&input)?;
                let entity = entity.get("entity_id").and_then(Value::as_str);
                self.infer(entity.map(str::to_owned)).await
            }
            _ => Err(ContractError::internal().into()),
        }
    }
}

impl Module for Projects {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn jobs(&self) -> &'static [&'static str] {
        &["index_entities"]
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(self.run(call).await?) })
    }

    fn run_job<'a>(&'a self, job: &'a Job, run: &'a dyn JobRun) -> Reply<'a, JobEnd, JobFailure> {
        Box::pin(async {
            match job.kind.as_str() {
                "index_entities" => index::index(&self.store, &*self.infer, run).await?,
                _ => return Err(ContractError::internal().into()),
            }
            Ok(JobEnd::Completed)
        })
    }

    fn schedule(&self) -> Reply<'_, Option<i64>> {
        Box::pin(async { Ok(index::schedule(&self.store).await?) })
    }
}
