//! The tools of the projects.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::{
    ENTITY_INPUT, ENTITY_PATCH, IMPORT_INPUT, KINDS, LINK_INPUT, RECORD_INPUT, RULE_INPUT,
    SEARCH_INPUT, id,
};
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, any, array, boolean, number, object, one_of, record, string};
use hub_js::JsValue;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::ai::{AiConfig, Infer, QueryVectors};
use crate::data::{Data, js, new_id, object as value, string as string_of, truthy};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::module::{
    Access, Call, Job, JobEnd, JobFailure, JobRun, Module, Operation, Reply, Request, Response,
    Route,
};
use crate::presence::{is_shared, project_for_agent, shared_without_folder};
use crate::projects::deletion::Farewell;
use crate::projects::entities::{check_projects, link, require_entity, unlink};
use crate::projects::people::merge_people;
use crate::projects::processing::{Asked, Work, process};
use crate::projects::rules::Again;
use crate::projects::tasks::jira::Jira;
use crate::projects::{
    assistance, context, description, duplicates, evidence, files, index, listing, memories,
    merging, notes, records, reviews, rules, search, sources, suggestions, tasks,
};
use crate::schedules::Agenda;
use crate::sharing::{Forum, Shift, Turn};
use crate::sql::{json, text, write};
use crate::store::Store;
use crate::transcriptions::MediaIndex;
use crate::{AgentContext, Caller, Context, Scope};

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
static ONE_ENTITY: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("entity_id", id().optional())]).strict());
static NOTHING: LazyLock<Schema> = LazyLock::new(|| object(vec![]).strict());
static ONLY_PAGE: LazyLock<Schema> = LazyLock::new(|| paged(vec![]));
static TIMELINE: LazyLock<Schema> = LazyLock::new(|| paged(vec![("project_id", id())]));
static SUGGESTIONS: LazyLock<Schema> = LazyLock::new(|| {
    let states = one_of(&["pending", "accepted", "rejected", "superseded"]);
    paged(vec![("state", states.default("pending"))])
});

const OPERATIONS: &[Operation] = &[
    Operation::read("list_entities")
        .input(&LIST_ENTITIES)
        .scoped(),
    Operation::read("get_entity").input(&ONLY_ID).scoped(),
    Operation::write("create_entity").input(&ENTITY_INPUT),
    Operation::write("update_entity").input(&UPDATE_ENTITY),
    Operation::write("delete_entity").input(&ONLY_ID),
    Operation::write("import_source").input(&IMPORT_INPUT),
    Operation::read("search").input(&SEARCH_INPUT).scoped(),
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
    Operation::write("infer_projects").input(&ONE_ENTITY),
    Operation::write("remember").input(&memories::REMEMBER),
    Operation::read("list_memories")
        .input(&memories::LIST)
        .scoped(),
    Operation::write("manage_memory").input(&memories::MANAGE),
    Operation::write("tidy_memory").input(&memories::TIDY),
    Operation::read("health").input(&memories::HEALTH).scoped(),
    Operation::write("import_file").input(&files::IMPORT_FILE),
    Operation::read("get_file").input(&files::GET_FILE).scoped(),
    Operation::write("create_rule").input(&RULE_INPUT),
    Operation::read("list_rules").input(&NOTHING).scoped(),
    Operation::write("update_rule").input(&rules::UPDATE_RULE),
    Operation::write("reprocess")
        .input(&rules::REPROCESS)
        .wakes_jobs(),
    Operation::write("infer_identities").input(&ONE_ENTITY),
    Operation::write("rebuild_embeddings")
        .input(&NOTHING)
        .wakes_jobs(),
    Operation::read("review").input(&ONLY_PAGE).scoped(),
    Operation::read("pending_summary").input(&NOTHING).scoped(),
    Operation::read("timeline").input(&TIMELINE).scoped(),
    Operation::read("list_identity_proposals")
        .input(&reviews::PROPOSALS)
        .scoped(),
    Operation::write("review_identity")
        .input(&reviews::DECISION)
        .wakes_jobs(),
    Operation::write("dedupe_people").input(&NOTHING),
    Operation::read("list_duplicate_proposals")
        .input(&reviews::PROPOSALS)
        .scoped(),
    Operation::write("review_duplicate")
        .input(&reviews::DECISION)
        .wakes_jobs(),
    Operation::read("list_project_suggestions")
        .input(&SUGGESTIONS)
        .scoped(),
    Operation::write("review_project_suggestion").input(&suggestions::REVIEW),
    Operation::read("context").input(&context::INPUT).scoped(),
    Operation::read("list_tasks").input(&tasks::LIST).scoped(),
    Operation::read("get_task").input(&ONLY_ID).scoped(),
    Operation::write("save_task").input(&tasks::SAVE),
    Operation::write("sync_tasks").input(&tasks::SYNC),
    Operation::read("task_stats").input(&tasks::STATS).scoped(),
    Operation::read("list_notes").input(&notes::LIST).scoped(),
    Operation::write("write_note").input(&notes::WRITE),
    Operation::write("finish_notes").input(&notes::FINISH),
    Operation::write("merge_projects").input(&merging::INPUT),
    Operation::read("suggest_projects")
        .input(&assistance::SUGGEST)
        .scoped(),
    Operation::read("draft_profile")
        .input(&assistance::DRAFT)
        .scoped(),
    Operation::write("save_project_company").input(&assistance::COMPANY),
];

const ROUTES: &[Route] = &[
    Route::new("PUT", "/api/memory/projects/:id/archive", Access::Session),
    Route::new("POST", "/api/memory/search", Access::Session),
    Route::new("GET", "/api/memory/files/:version", Access::Session),
    Route::new(
        "GET",
        "/api/memory/files/:version/pages/:page",
        Access::Session,
    ),
    Route::new("GET", "/api/memory/originals/:version", Access::Session),
];

/// Until asking again whether another hub took the facts of a shared source.
const PEER_WAIT: Duration = Duration::from_secs(30);

/// The modules this one asks something of.
#[derive(Clone)]
pub struct Neighbors {
    pub farewell: Arc<dyn Farewell>,
    pub infer: Arc<dyn Infer>,
    pub media: Arc<dyn MediaIndex>,
    pub tracking: Arc<dyn Tracking>,
    pub agenda: Arc<dyn Agenda>,
    pub forum: Arc<dyn Forum>,
    pub shift: Arc<dyn Shift>,
    pub jira: Jira,
}

/// Whoever follows the active projects.
pub trait Tracking: Send + Sync {
    /// The project was archived or is active again.
    fn changed<'a>(&'a self, project: &'a str) -> Reply<'a, ()>;
}

pub struct Projects {
    store: Store,
    neighbors: Neighbors,
    queries: QueryVectors,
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

fn version_of(payload: &JsValue) -> String {
    let version = payload.get("version_id");
    version
        .and_then(|id| string_of(Some(id)))
        .unwrap_or_default()
}

fn typed<T: serde::de::DeserializeOwned>(input: &Value) -> Result<T, ContractError> {
    serde_json::from_value(input.clone()).map_err(|_| ContractError::internal())
}

impl Projects {
    pub fn new(store: Store, neighbors: Neighbors) -> Self {
        let queries = QueryVectors::new(neighbors.infer.clone());
        Self {
            store,
            neighbors,
            queries,
        }
    }

    fn work<'a>(&'a self, config: &'a AiConfig, run: &'a dyn JobRun) -> Work<'a> {
        Work {
            store: &self.store,
            infer: &*self.neighbors.infer,
            config,
            run,
        }
    }

    /// The job `process`. The facts of a source that is shared are taken by one of its hubs.
    async fn process(&self, job: &Job, run: &dyn JobRun) -> Result<JobEnd, JobFailure> {
        let mut config = self.store.read(AiConfig::load).await?;
        let told = |key: &str| run.progress(value([(key, js(true))]));
        if truthy(job.payload.get("index_only")) {
            config.extraction = "disabled".into();
            told("index_only").await?;
        }
        let asked = Asked::of(&job.payload);
        let version = version_of(&job.payload);
        let turn = match asked == Asked::default() {
            true => self.neighbors.shift.turn(&version, &config).await?,
            false => Turn::Ours(Vec::new()),
        };
        let claims = match turn {
            Turn::Ours(claims) => claims,
            Turn::Done => {
                config.extraction = "disabled".into();
                told("shared_result_reused").await?;
                Vec::new()
            }
            Turn::Theirs => {
                run.progress(value([("stage", js("waiting_for_peer"))]))
                    .await?;
                return Ok(JobEnd::Later(PEER_WAIT));
            }
        };
        if asked.identity_only {
            told("identity_only").await?;
        }
        if asked.projects_only {
            told("projects_only").await?;
        }
        let extracted = process(self.work(&config, run), &version, asked, &job.id).await?;
        if extracted {
            self.neighbors.shift.publish(claims).await?;
        }
        self.store.changed();
        Ok(JobEnd::Completed)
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
            let homeless = shared_without_folder(sql, &Scope::default())?;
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
        let queued = write(&self.store.context.db, work).await?;
        if queued > 0 {
            self.store.changed();
        }
        Ok(value([("queued", js(queued))]))
    }

    async fn tidy(&self, input: Value, author: String) -> Result<JsValue> {
        let now = self.store.context.clock.now_ms();
        let work = move |sql: &hub_store::Transaction<'_>| {
            memories::request_tidy(sql, &input, &author, now)
        };
        let answer = write(&self.store.context.db, work).await?;
        if answer.get("queued") == Some(&JsValue::Bool(true)) {
            self.store.changed();
        }
        Ok(answer)
    }

    async fn rebuild(&self) -> Result<JsValue> {
        let (model, queued) = self.store.change(rules::rebuild_embeddings).await?;
        let switches = &self.store.context.switches;
        let media = match switches.enabled(ModuleId::Transcriptions) {
            true => self.neighbors.media.rebuild(&model).await?,
            false => 0,
        };
        Ok(value([
            ("queued", js(queued + media)),
            ("model", js(model)),
            ("media_queued", js(media)),
        ]))
    }

    async fn context(&self, call: Call) -> Result<JsValue> {
        let Context {
            db,
            switches,
            clock,
            ..
        } = &self.store.context;
        let (agenda, media) = (self.neighbors.agenda.clone(), self.neighbors.media.clone());
        let schedules = switches.enabled(ModuleId::Schedules);
        let recordings = switches.enabled(ModuleId::Transcriptions);
        let forum = self.has_forum() && switches.collaboration();
        let extras = move |sql: &hub_store::Transaction<'_>, project: Option<&str>| {
            let schedules = match schedules {
                true => agenda.attention(sql, project)?,
                false => None,
            };
            let media = match recordings {
                true => Some(media.capabilities(sql)?),
                false => None,
            };
            Ok(context::Extras {
                schedules,
                media,
                forum,
            })
        };
        let now = clock.now_ms();
        let work = move |sql: &hub_store::Transaction<'_>| {
            let agent = call.caller.agent.as_ref();
            context::context(sql, &call.input, agent, &call.scope, now, extras)
        };
        write(db, work).await
    }

    fn has_forum(&self) -> bool {
        self.store.context.switches.enabled(ModuleId::Sharing) && self.neighbors.forum.open()
    }

    /// The other people of a shared project read there what the agents are doing.
    async fn tell(&self, project: &str, said: String, agent: &AgentContext) -> Result<()> {
        if !self.has_forum() {
            return Ok(());
        }
        let id = project.to_owned();
        if self.store.read(move |sql| is_shared(sql, &id)).await? {
            self.neighbors.forum.tell(project, said, agent).await?;
        }
        Ok(())
    }

    async fn write_note(&self, call: Call) -> Result<JsValue> {
        let agent = call.caller.agent.clone();
        let mut note = Data::new(Some(
            &notes::save_note(&self.store, call.input, call.caller).await?,
        ));
        if let (Some(agent), Some(project)) = (agent, note.string("project_id")) {
            let of = |key: &str| note.string(key).unwrap_or_default();
            let said = format!("[{}] {}", of("state"), of("text"));
            if self.tell(&project, said, &agent).await.is_err() {
                note.set("sharing_status", "local_only");
                let detail = "La nota quedó local; revisá los permisos del proyecto para \
                              publicarla.";
                note.set("sharing_detail", detail);
            }
        }
        Ok(note.into_value())
    }

    async fn finish_notes(&self, call: Call) -> Result<JsValue> {
        let agent = call.caller.agent.as_ref();
        let state = call.input["state"].as_str().unwrap_or_default();
        let summary = call.input["summary"].as_str();
        let said = format!("[{state}] {}", summary.unwrap_or("Trabajo finalizado."));
        let (answer, projects) = notes::finish(&self.store, call.input, agent).await?;
        for project in projects {
            if let Some(agent) = agent {
                // The notes are closed here all the same.
                let _ = self.tell(&project, said.clone(), agent).await;
            }
        }
        Ok(answer)
    }

    async fn run(&self, call: Call) -> Result<JsValue> {
        match call.operation.as_str() {
            "context" => return self.context(call).await,
            "write_note" => return self.write_note(call).await,
            "finish_notes" => return self.finish_notes(call).await,
            _ => {}
        }
        let Call {
            operation,
            input,
            caller,
            scope,
            cancel,
            ..
        } = call;
        let (actor, author) = (caller.actor.clone(), caller.author());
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
                self.neighbors.farewell.before(&id).await?;
                store.delete(&id, self.neighbors.farewell.clone()).await?;
                Ok(value([
                    ("deleted", js(true)),
                    ("backups_preserved", js(true)),
                ]))
            }
            "import_source" => self.import(input, &actor).await,
            "search" => search::search(store, &self.queries, input, scope).await,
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
            "remember" => memories::remember(store, &input, &author).await,
            "list_memories" => {
                store
                    .read(move |sql| memories::list(sql, &input, &scope))
                    .await
            }
            "manage_memory" => {
                store
                    .change(move |sql| memories::manage(sql, &input, &author))
                    .await
            }
            "tidy_memory" => self.tidy(input, author).await,
            "health" => {
                let now = store.context.clock.now_ms();
                store
                    .read(move |sql| memories::health(sql, input["project_id"].as_str(), now))
                    .await
            }
            "import_file" => files::import(store, input, &author).await,
            "get_file" => files::get(store, &*self.neighbors.infer, &input, &cancel).await,
            "create_rule" => store.change(move |sql| rules::create(sql, &input)).await,
            "list_rules" => store.read(move |sql| rules::list(sql, &scope)).await,
            "update_rule" => store.change(move |sql| rules::update(sql, &input)).await,
            "reprocess" | "infer_identities" => {
                let what = match operation.as_str() {
                    "reprocess" => Again::Everything {
                        force: input["force"] == true,
                    },
                    _ => Again::Identities,
                };
                let work = move |sql: &hub_store::Transaction<'_>| {
                    rules::reprocess(sql, input["entity_id"].as_str(), what)
                };
                let queued = store.change(work).await?;
                Ok(value([("queued", js(queued))]))
            }
            "rebuild_embeddings" => self.rebuild().await,
            "review" => {
                store
                    .read(move |sql| reviews::pending(sql, &input, &scope))
                    .await
            }
            "pending_summary" => {
                let connections = store.context.switches.enabled(ModuleId::Connections);
                store
                    .read(move |sql| reviews::summary(sql, &scope, connections))
                    .await
            }
            "timeline" => {
                store
                    .read(move |sql| reviews::timeline(sql, &input, &scope))
                    .await
            }
            "list_identity_proposals" => {
                store
                    .read(move |sql| reviews::identities(sql, &input))
                    .await
            }
            "list_duplicate_proposals" => {
                store
                    .read(move |sql| reviews::duplicates(sql, &input))
                    .await
            }
            "review_identity" | "review_duplicate" => {
                let (id, decision) = (named("id"), named("decision"));
                let work = move |sql: &hub_store::Transaction<'_>| match operation.as_str() {
                    "review_identity" => {
                        reviews::review_identity(sql, &id, &decision, &actor, false)
                    }
                    _ => reviews::review_duplicate(sql, &id, &decision, &actor),
                };
                store.change(work).await
            }
            "dedupe_people" => {
                let work = |sql: &hub_store::Transaction<'_>| {
                    json(&enqueue(sql, "dedupe_people", value([]), "dedupe:people")?)
                };
                store.change(work).await
            }
            "list_project_suggestions" => {
                store
                    .read(move |sql| suggestions::list(sql, &input, &scope))
                    .await
            }
            "review_project_suggestion" => {
                store
                    .change(move |sql| suggestions::review(sql, &input, &author))
                    .await
            }
            "list_tasks" => {
                store
                    .read(move |sql| tasks::list(sql, &input, &scope))
                    .await
            }
            "get_task" => {
                let id = named("id");
                store.read(move |sql| tasks::detail(sql, &id)).await
            }
            "save_task" => Ok(tasks::save(store, &self.neighbors.jira, input, author).await?),
            "sync_tasks" => {
                let agent = caller.agent.as_ref().map(|agent| agent.agent_id.as_str());
                let jira = &self.neighbors.jira;
                Ok(tasks::jira::sync(store, jira, &input, &author, agent).await?)
            }
            "merge_projects" => {
                store
                    .change(move |sql| merging::merge(sql, &input, &actor))
                    .await
            }
            "suggest_projects" => assistance::suggest(store, &self.queries, input, scope).await,
            "draft_profile" => {
                assistance::draft(store, &*self.neighbors.infer, &input, &cancel).await
            }
            "save_project_company" => {
                store
                    .change(move |sql| assistance::save_company(sql, &input, &author))
                    .await
            }
            "task_stats" => {
                let now = store.context.clock.now_ms();
                store
                    .read(move |sql| tasks::stats::stats(sql, &input, &scope, now))
                    .await
            }
            // Those that went quiet are closed first.
            "list_notes" => {
                write(&store.context.db, move |sql| {
                    notes::list(sql, &input, &scope)
                })
                .await
            }
            _ => Err(ContractError::internal().into()),
        }
    }
}

impl Projects {
    async fn route(&self, route: &'static Route, request: Request) -> Result<Response> {
        let param = |name: &str| request.param(name).unwrap_or_default().to_owned();
        let store = &self.store;
        Ok(match route.path {
            "/api/memory/projects/:id/archive" => {
                let project = param("id");
                ONLY_ID.parse(Some(&json!({ "id": project })))?;
                let body = request.body.as_ref().map(JsValue::to_serde);
                let (answer, changed) = store.set_archived(&project, body.as_ref()).await?;
                if changed {
                    self.neighbors.tracking.changed(&project).await?;
                }
                Response::json(200, answer)
            }
            "/api/memory/search" => {
                let body = request.body.as_ref().map(JsValue::to_serde);
                let (queries, cancel) = (&self.queries, &request.cancel);
                let found = search::global::search(store, queries, body.as_ref(), cancel);
                Response::json(200, found.await?)
            }
            "/api/memory/files/:version" => files::download(store, &param("version")).await?,
            "/api/memory/files/:version/pages/:page" => {
                let params = json!({ "version": param("version"), "page": param("page") });
                let infer = &*self.neighbors.infer;
                files::download_page(store, infer, &params, &request.cancel).await?
            }
            "/api/memory/originals/:version" => {
                let (directory, version) = (store.context.directory.clone(), param("version"));
                let read = move |sql: &hub_store::Transaction<'_>| {
                    sources::original(sql, &directory, &version)
                };
                Response::json(200, store.read(read).await?)
            }
            _ => return Err(ContractError::internal().into()),
        })
    }
}

impl Module for Projects {
    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move { Ok(self.route(route, request).await?) })
    }

    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn jobs(&self) -> &'static [&'static str] {
        &[
            "process",
            "describe_source",
            "index_entities",
            "tidy_memory",
            "dedupe_people",
        ]
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(self.run(call).await?) })
    }

    fn run_job<'a>(&'a self, job: &'a Job, run: &'a dyn JobRun) -> Reply<'a, JobEnd, JobFailure> {
        Box::pin(async {
            match job.kind.as_str() {
                "process" => return self.process(job, run).await,
                "describe_source" => {
                    let config = self.store.read(AiConfig::load).await?;
                    let version = version_of(&job.payload);
                    description::describe(self.work(&config, run), &version).await?;
                }
                "dedupe_people" => {
                    let config = self.store.read(AiConfig::load).await?;
                    duplicates::dedupe(self.work(&config, run)).await?;
                    self.store.changed();
                }
                "index_entities" => {
                    index::index(&self.store, &*self.neighbors.infer, run).await?;
                }
                "tidy_memory" => {
                    memories::tidy(&self.store, &job.payload, run).await?;
                    self.store.changed();
                }
                _ => return Err(ContractError::internal().into()),
            }
            Ok(JobEnd::Completed)
        })
    }

    fn schedule(&self) -> Reply<'_, Option<i64>> {
        Box::pin(async { Ok(index::schedule(&self.store).await?) })
    }
}
