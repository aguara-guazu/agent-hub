//! The job queue against the one of 1.0.3: what it claims, what it leaves after each end of a job,
//! and jobs that one starts and the other finishes. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hub_contracts::ContractError;
use hub_contracts::modules::{MODULES, ModuleId};
use hub_js::JsValue;
use hub_memory::ai::{AiConfig, Embeddings, Infer};
use hub_memory::jobs::{Runner, Wake, Worker, retain};
use hub_memory::projects::deletion::Farewell;
use hub_memory::projects::operations::Projects;
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{
    Call, Cancel, CancelHandle, Clock, Context, Error, Job, JobEnd, JobFailure, JobRun, Module,
    Registry, Reply, Signals, Switches, SystemClock,
};
use hub_store::vault::Vault;
use hub_store::{Database, DatabaseOptions};
use serde_json::{Value, json};

#[derive(Default)]
struct Toggles(Mutex<HashSet<ModuleId>>);

impl Toggles {
    fn set_off(&self, ids: &Value) {
        let ids: Vec<&str> = ids
            .as_array()
            .unwrap()
            .iter()
            .flat_map(Value::as_str)
            .collect();
        let modules = MODULES.iter().map(|module| module.id);
        *self.0.lock().unwrap() = modules.filter(|id| ids.contains(&id.as_str())).collect();
    }
}

impl Switches for Toggles {
    fn enabled(&self, module: ModuleId) -> bool {
        !self.0.lock().unwrap().contains(&module)
    }
    fn collaboration(&self) -> bool {
        true
    }
}

#[derive(Default)]
struct Notices {
    wake: Arc<Wake>,
    seen: Mutex<Vec<&'static str>>,
}

impl Signals for Notices {
    fn changed(&self, resource: &'static str) {
        self.seen.lock().unwrap().push(resource);
    }
    fn wake_jobs(&self) {
        self.wake.kick();
    }
    fn sharing_dirty(&self) {
        self.seen.lock().unwrap().push("sharing");
    }
}

struct Nobody;

impl Farewell for Nobody {
    fn before(&self, _: &str) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn release(&self, _: &hub_store::Transaction<'_>, _: &str) -> Result<(), Error> {
        Ok(())
    }
}

/// What happens while the engine works, and what it answers, as in the reference program.
#[derive(Default)]
struct During {
    what: Value,
    texts: Vec<Vec<String>>,
    stop: Option<CancelHandle>,
}

struct Engine {
    db: Database,
    toggles: Arc<Toggles>,
    during: Arc<Mutex<During>>,
    runner: Arc<Mutex<Option<Arc<Runner>>>>,
}

impl Engine {
    async fn happen(&self) -> Result<Value, JobFailure> {
        let what = self.during.lock().unwrap().what.clone();
        for query in what["sql"].as_array().into_iter().flatten() {
            let query = query.as_str().unwrap().to_owned();
            self.db.query(query, vec![]).await.unwrap();
        }
        if what["off"].is_array() {
            self.toggles.set_off(&what["off"]);
            self.runner
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .refresh_modules();
        }
        if what["stop"] == true {
            self.during.lock().unwrap().stop.as_ref().unwrap().cancel();
        }
        let Value::Array(error) = &what["error"] else {
            return Ok(what);
        };
        Err(failure(
            error[0].as_u64().unwrap() as u16,
            error[1].as_str().unwrap(),
            error[2] == true,
            error[3].as_u64().unwrap(),
        ))
    }
}

/// `ProviderError` of 1.0.3 when there are `seconds`, `MemoryError` with a status and `Error`
/// without one.
fn failure(status: u16, message: &str, transient: bool, seconds: u64) -> JobFailure {
    if status == 0 {
        return JobFailure::default();
    }
    if seconds == 0 {
        let error = ContractError::new(status, message);
        return ContractError { transient, ..error }.into();
    }
    let limited = status == 429;
    let refused = status == 401 || status == 403;
    let (status, message) = match (limited, refused) {
        (true, _) => (
            503,
            "La fuente limitó la cantidad de pedidos; se reintenta más tarde".to_owned(),
        ),
        (_, true) => (
            409,
            "La fuente requiere reconectar la cuenta o revisar permisos".to_owned(),
        ),
        _ => (502, format!("La fuente respondió HTTP {status}")),
    };
    let error = ContractError {
        transient: limited,
        ..ContractError::new(status, message)
    };
    JobFailure {
        retry_after: Some(Duration::from_secs(seconds)),
        ..error.into()
    }
}

impl Infer for Engine {
    fn embed<'a>(
        &'a self,
        _: &'a AiConfig,
        texts: Vec<String>,
        _: bool,
        _: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        Box::pin(async move {
            self.during.lock().unwrap().texts.push(texts.clone());
            let what = self.happen().await?;
            let vector = |text: &String| {
                let units = text.encode_utf16().count();
                vec![
                    units as f64,
                    f64::from(u32::from(text.chars().next().unwrap())),
                    1.0,
                ]
            };
            Ok(Embeddings {
                model: what["model"].as_str().unwrap_or("model").to_owned(),
                vectors: texts.iter().map(vector).collect(),
            })
        })
    }
}

/// The rest of the kinds, whose modules are not here yet.
struct Rest(Arc<Engine>);

impl Module for Rest {
    fn jobs(&self) -> &'static [&'static str] {
        &[
            "sync",
            "gmail",
            "google_document",
            "google_repair",
            "process",
            "describe_source",
            "tidy_memory",
            "dedupe_people",
            "media",
            "recording",
        ]
    }
    fn call(&self, _: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Err(ContractError::internal()) })
    }
    fn run_job<'a>(&'a self, _: &'a Job, _: &'a dyn JobRun) -> Reply<'a, JobEnd, JobFailure> {
        Box::pin(async {
            self.0.happen().await?;
            Ok(JobEnd::Completed)
        })
    }
}

struct World {
    context: Context,
    toggles: Arc<Toggles>,
    during: Arc<Mutex<During>>,
    runner: Arc<Runner>,
}

fn context(memory: &Path, switches: Arc<Toggles>, notices: Arc<Notices>) -> Context {
    let file = memory.join("memory-v1.sqlite");
    Context {
        db: Database::open(&file, DatabaseOptions::default()).unwrap(),
        directory: memory.to_owned(),
        vault: Arc::new(Vault::new(memory)),
        clock: Arc::new(SystemClock),
        signals: notices,
        switches,
    }
}

fn registry(context: &Context, modules: Vec<Arc<dyn Module>>) -> Arc<Registry> {
    let records = Arc::new(Store::new(context.clone()));
    Arc::new(Registry::new(modules, records, context.switches.clone(), || {}).unwrap())
}

fn open(memory: &Path) -> World {
    let toggles = Arc::new(Toggles::default());
    let context = context(memory, toggles.clone(), Arc::default());
    let engine = Arc::new(Engine {
        db: context.db.clone(),
        toggles: toggles.clone(),
        during: Arc::default(),
        runner: Arc::default(),
    });
    let projects = Projects::new(
        Store::new(context.clone()),
        Arc::new(Nobody),
        engine.clone(),
    );
    let modules: Vec<Arc<dyn Module>> = vec![Arc::new(Rest(engine.clone())), Arc::new(projects)];
    let runner = Arc::new(Runner::new(context.clone(), registry(&context, modules)));
    *engine.runner.lock().unwrap() = Some(runner.clone());
    World {
        during: engine.during.clone(),
        context,
        toggles,
        runner,
    }
}

fn from_now(at: Option<i64>) -> Value {
    let seconds = at.map(|at| (at - SystemClock.now_ms()) as f64 / 1000.0);
    json!({ "seconds": seconds })
}

async fn step(world: &World, name: &str, args: &[Value]) -> Value {
    let (db, runner) = (&world.context.db, &world.runner);
    match name {
        "sql" => {
            for query in args {
                let query = query.as_str().unwrap().to_owned();
                let done = db.query(query.clone(), vec![]).await;
                done.unwrap_or_else(|error| panic!("{error}: {query}"));
            }
            Value::Null
        }
        "rows" => {
            let rows = db.query(args[0].as_str().unwrap().to_owned(), vec![]).await;
            jsons(&rows.unwrap()).unwrap().to_serde()
        }
        "modules" => {
            world.toggles.set_off(&args[0]);
            Value::Null
        }
        "claim" => match runner.claim().await.unwrap() {
            Some(job) => json!([
                job.id,
                job.kind,
                job.attempts,
                job.max_attempts,
                job.payload.to_serde()
            ]),
            None => Value::Null,
        },
        "next" => {
            let (job, lease) = runner.next().await.unwrap();
            json!([job, lease])
        }
        "schedule" => from_now(runner.schedule().await.unwrap()),
        "once" => {
            let (handle, stop) = Cancel::pair();
            *world.during.lock().unwrap() = During {
                what: args[0].clone(),
                texts: Vec::new(),
                stop: Some(handle),
            };
            let ran = runner.once(&stop).await.unwrap();
            json!([ran, world.during.lock().unwrap().texts])
        }
        "retain" => {
            let wait = write(db, retain).await.unwrap();
            json!({ "seconds": wait as f64 / 1000.0 })
        }
        "compact" => {
            let read = write(db, |sql| Ok(sql.compact_changes()?)).await.unwrap();
            json!({ "seconds": if read == 256 { 1.0 } else { 86_400.0 } })
        }
        other => panic!("{other}"),
    }
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn reference(memory: &Path, steps: &Path) -> Child {
    Command::new("node")
        .arg(fixtures().join("jobs-reference.mjs"))
        .args([memory, steps])
        .env("REPOSITORY", fixtures().join("../../../../.."))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn answers(program: Child) -> Vec<Value> {
    let output = program.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Two instants of the two runs are the same within a margin; the rest is to be equal.
fn same(ours: &Value, theirs: &Value) -> bool {
    match (&ours["seconds"], &theirs["seconds"]) {
        (Value::Number(a), Value::Number(b)) => {
            (a.as_f64().unwrap() - b.as_f64().unwrap()).abs() < 20.0
        }
        // SQLite of each side writes the whole numbers it computes in its own way.
        _ => ours == theirs || hub_js_text(ours) == hub_js_text(theirs),
    }
}

fn hub_js_text(value: &Value) -> String {
    hub_js::stringify(&JsValue::from(value))
}

struct Memory(PathBuf);

impl Memory {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (id, next) = (std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let directory = std::env::temp_dir().join(format!("hub-jobs-{name}-{id}-{next}"));
        std::fs::create_dir_all(&directory).unwrap();
        Self(directory)
    }

    fn steps(&self, steps: &Value) -> PathBuf {
        let file = self.0.join("steps.json");
        std::fs::write(&file, serde_json::to_vec(steps).unwrap()).unwrap();
        file
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn compare(name: &str, fixture: Value) {
    let (theirs, ours) = (Memory::new(name), Memory::new(name));
    let program = reference(&theirs.0, &theirs.steps(&fixture));
    let world = open(&ours.0);
    let mut here = Vec::new();
    for entry in fixture.as_array().unwrap() {
        let entry = entry.as_array().unwrap();
        here.push(step(&world, entry[0].as_str().unwrap(), &entry[1..]).await);
    }
    world.context.db.close();
    let there = answers(program);
    let mut different = Vec::new();
    for (at, (ours, theirs)) in here.iter().zip(&there).enumerate() {
        if !same(ours, theirs) {
            let step: String = fixture[at].to_string().chars().take(300).collect();
            different.push(format!("{at} {step}\n  here  {ours}\n  1.0.3 {theirs}"));
        }
    }
    assert_eq!(here.len(), there.len());
    assert!(different.is_empty(), "{}", different.join("\n"));
}

#[tokio::test]
async fn jobs_end_and_leave_the_same_as_in_1_0_3() {
    let steps = std::fs::read(fixtures().join("jobs-steps.json")).unwrap();
    compare("steps", serde_json::from_slice(&steps).unwrap()).await;
}

/// Linear congruential generator, so that a failure can be repeated.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963);
        (self.0 >> 33) % sides
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.roll(items.len() as u64) as usize]
    }
}

/// Jobs of every kind in every state, with what makes one wait for another.
fn queue(dice: &mut Dice) -> String {
    let kinds: Vec<&str> = MODULES
        .iter()
        .flat_map(|module| module.jobs.iter().copied())
        .collect();
    let mut rows = Vec::new();
    for at in 0..2 + dice.roll(9) {
        let kind = match dice.roll(3) {
            0 => dice.pick(&[
                "sync",
                "gmail",
                "dedupe_people",
                "tidy_memory",
                "index_entities",
            ]),
            _ => dice.pick(&kinds),
        };
        let mut payload = serde_json::Map::new();
        if dice.roll(2) == 0 {
            payload.insert("version_id".into(), dice.pick(&["v1", "v2"]).into());
        }
        if dice.roll(3) == 0 {
            let flags = [json!(true), json!(1), json!("true"), json!(false), json!(0)];
            let flag = dice.roll(5) as usize;
            payload.insert("index_only".into(), flags[flag].clone());
        }
        if ["sync", "gmail"].contains(&kind) {
            payload.insert("connector_id".into(), dice.pick(&["c1", "c2"]).into());
            if dice.roll(3) == 0 {
                payload.insert("since".into(), "2024-01-01".into());
            }
        }
        let state = dice.pick(&[
            "queued",
            "queued",
            "queued",
            "waiting",
            "running",
            "completed",
        ]);
        let year = dice.pick(&[2020, 2020, 2020, 2020, 2090 + at]);
        let created = dice.roll(3) * 100 + at;
        let (owner, lease) = match state {
            "running" => (dice.pick(&["'x'", "NULL"]), "'2095-01-01T00:00:00.000Z'"),
            _ => ("NULL", "NULL"),
        };
        rows.push(format!(
            "('j{at}','{kind}','{}','j{at}','{state}','{year}-01-01T00:00:00.000Z',\
             '2021-01-01T00:00:00.{created:03}Z',{owner},{lease})",
            Value::Object(payload)
        ));
    }
    format!(
        "INSERT INTO jobs(id,kind,payload,dedupe_key,state,available_at,created_at,lease_owner,\
         lease_until) VALUES{}",
        rows.join(",")
    )
}

#[tokio::test]
async fn any_queue_is_claimed_in_the_order_of_1_0_3() {
    let mut dice = Dice(2026);
    let mut steps = Vec::new();
    for _ in 0..400 {
        let off: Vec<&str> = match dice.roll(3) {
            0 => vec![dice.pick(&["connections", "transcriptions", "sharing", "memory"])],
            _ => vec![],
        };
        steps.push(json!(["modules", off]));
        steps.push(json!(["sql", "DELETE FROM jobs", queue(&mut dice)]));
        steps.push(json!(["next"]));
        for _ in 0..5 {
            steps.push(json!(["claim"]));
        }
        steps.push(json!(["next"]));
        let end = "UPDATE jobs SET state='completed' WHERE id=(SELECT id FROM jobs WHERE \
                   state='running' ORDER BY id LIMIT 1)";
        steps.push(json!(["sql", end]));
        steps.push(json!(["claim"]));
    }
    compare("random", Value::Array(steps)).await;
}

const INDEX_JOB: &str = "INSERT INTO jobs(id,kind,dedupe_key) \
                         VALUES('i1','index_entities','entity-index:model')";
const EXPIRE: &str = "UPDATE jobs SET lease_until='2025-01-01T00:00:00.000Z'";
const JOBS: &str = "SELECT id,state,attempts,lease_owner,error,progress->>'stage' AS stage FROM \
                    jobs ORDER BY id";
const ENABLE: &str = "INSERT INTO settings(key,value) VALUES('ai','{\"embeddings_enabled\":true,\
                      \"embedding_model\":\"model\"}')";
const ENTITY: &str = "INSERT INTO entities(id,kind,title) VALUES('e1','note','Nota')";

#[tokio::test]
async fn a_job_one_left_halfway_is_finished_by_the_other() {
    let alone = json!(["modules", ["connections", "transcriptions"]]);
    let start = json!([alone, ["sql", ENABLE, ENTITY, INDEX_JOB], ["claim"]]);
    let finish = json!([
        alone,
        ["next"],
        ["claim"],
        ["sql", EXPIRE],
        ["schedule"],
        ["rows", JOBS],
        ["once", {}],
        ["rows", JOBS],
        [
            "rows",
            "SELECT entity_id,model,hex(embedding) AS v FROM entity_embeddings"
        ]
    ]);
    let here = async |memory: &Memory, steps: &Value| {
        let world = open(&memory.0);
        let mut answers = Vec::new();
        for entry in steps.as_array().unwrap() {
            let entry = entry.as_array().unwrap();
            answers.push(step(&world, entry[0].as_str().unwrap(), &entry[1..]).await);
        }
        world.context.db.close();
        answers
    };
    let (first, second) = (Memory::new("left"), Memory::new("left"));
    answers(reference(&first.0, &first.steps(&start)));
    let ours = here(&first, &finish).await;
    here(&second, &start).await;
    let theirs = answers(reference(&second.0, &second.steps(&finish)));
    for answers in [&ours, &theirs] {
        // The lease of the other one is respected while it lasts.
        assert!(answers[1][1].as_i64().unwrap() > SystemClock.now_ms());
        assert_eq!(answers[2], Value::Null);
        assert_eq!(answers[5][0]["state"], "queued");
        assert_eq!(answers[6][0], true);
        assert_eq!(answers[7][0]["state"], "completed");
        assert_eq!(answers[7][0]["attempts"].as_f64(), Some(2.0));
        assert_eq!(answers[8].as_array().unwrap().len(), 1);
    }
    assert_eq!(ours[5..], theirs[5..]);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_job_is_claimed_by_two() {
    const TOTAL: usize = 400;
    let memory = Memory::new("both");
    let worlds = [open(&memory.0), open(&memory.0)];
    let numbers = format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{TOTAL}) INSERT \
         INTO jobs(id,kind,dedupe_key,created_at) SELECT 'j'||i,'process','j'||i,\
         strftime('%Y-%m-%dT%H:%M:%fZ','2025-01-01','+'||i||' seconds') FROM n"
    );
    step(&worlds[0], "sql", &[numbers.into()]).await;
    let program = reference(&memory.0, &memory.steps(&json!([["drain"]])));
    let ready = "SELECT 1 FROM settings WHERE key='ready'";
    let start = Instant::now();
    while step(&worlds[0], "rows", &[ready.into()]).await == json!([]) {
        assert!(start.elapsed() < Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let drain = async |world: &World| {
        let mut taken = Vec::new();
        while let Some(job) = world.runner.claim().await.unwrap() {
            let end = format!("UPDATE jobs SET state='completed' WHERE id='{}'", job.id);
            step(world, "sql", &[end.into()]).await;
            taken.push(job.id);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        taken
    };
    let (one, two) = tokio::join!(drain(&worlds[0]), drain(&worlds[1]));
    let three = answers(program).remove(0);
    let three: Vec<String> = serde_json::from_value(three).unwrap();
    assert!(!one.is_empty() && !two.is_empty() && !three.is_empty());
    let all: Vec<&String> = one.iter().chain(&two).chain(&three).collect();
    assert_eq!(all.len(), TOTAL);
    assert_eq!(all.iter().collect::<HashSet<_>>().len(), TOTAL);
}

/// Jobs that last until they are told to end, or until they are cut.
struct Slow {
    open: tokio::sync::Semaphore,
    begun: Mutex<HashMap<String, usize>>,
}

impl Default for Slow {
    fn default() -> Self {
        Self {
            open: tokio::sync::Semaphore::new(0),
            begun: Mutex::default(),
        }
    }
}

struct SlowModule(Arc<Slow>);

impl Module for SlowModule {
    fn jobs(&self) -> &'static [&'static str] {
        &["sync", "process", "media"]
    }
    fn call(&self, _: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Err(ContractError::internal()) })
    }
    fn run_job<'a>(&'a self, job: &'a Job, run: &'a dyn JobRun) -> Reply<'a, JobEnd, JobFailure> {
        Box::pin(async move {
            *self
                .0
                .begun
                .lock()
                .unwrap()
                .entry(job.id.clone())
                .or_default() += 1;
            match job
                .payload
                .get("what")
                .and_then(|what| what.as_str_units()?.to_utf8())
            {
                Some(what) if what == "break" => panic!("broken on purpose"),
                Some(what) if what == "later" => {
                    return Ok(JobEnd::Later(Duration::from_secs(600)));
                }
                _ => {}
            }
            let Some(permit) = run.cancel().or(self.0.open.acquire()).await else {
                run.check()?;
                return Err(ContractError::internal().into());
            };
            permit.unwrap().forget();
            Ok(JobEnd::Completed)
        })
    }
}

struct Service {
    _memory: Memory,
    context: Context,
    toggles: Arc<Toggles>,
    notices: Arc<Notices>,
    slow: Arc<Slow>,
    worker: Worker,
}

impl Service {
    fn new() -> Self {
        let memory = Memory::new("loop");
        let (toggles, notices) = (Arc::new(Toggles::default()), Arc::new(Notices::default()));
        let context = context(&memory.0, toggles.clone(), notices.clone());
        let slow = Arc::new(Slow::default());
        let registry = registry(&context, vec![Arc::new(SlowModule(slow.clone()))]);
        let runner = Runner::new(context.clone(), registry);
        Self {
            worker: Worker::new(runner, notices.wake.clone()),
            _memory: memory,
            context,
            toggles,
            notices,
            slow,
        }
    }

    async fn add(&self, id: &str, kind: &str, payload: &str) {
        let query = format!(
            "INSERT INTO jobs(id,kind,payload,dedupe_key) VALUES('{id}','{kind}','{payload}','{id}')"
        );
        self.context.db.query(query, vec![]).await.unwrap();
        self.notices.wake.kick();
    }

    async fn job(&self, id: &str) -> Value {
        let query = format!("SELECT state,attempts,lease_owner,error FROM jobs WHERE id='{id}'");
        let rows = self.context.db.query(query, vec![]).await.unwrap();
        jsons(&rows).unwrap().to_serde()[0].clone()
    }

    /// Until its module ran the job that many times.
    async fn inside(&self, id: &str, times: usize) {
        let start = Instant::now();
        while self.times(id) < times {
            assert!(start.elapsed() < Duration::from_secs(20), "{id}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn until(&self, id: &str, state: &str) -> Value {
        let start = Instant::now();
        loop {
            let job = self.job(id).await;
            if job["state"] == state {
                return job;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{id} {job}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn times(&self, id: &str) -> usize {
        self.slow
            .begun
            .lock()
            .unwrap()
            .get(id)
            .copied()
            .unwrap_or_default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_turned_off_gives_its_job_back_and_takes_it_again() {
    let service = Service::new();
    assert_eq!(service.worker.status().state, "starting");
    service.worker.start();
    service.add("import", "sync", "{}").await;
    service.add("text", "process", "{}").await;
    service.inside("import", 1).await;
    service.inside("text", 1).await;
    assert_eq!(service.worker.status().running, 2);

    service.toggles.set_off(&json!(["connections"]));
    service.worker.refresh_modules();
    let job = service.until("import", "queued").await;
    assert_eq!(
        (&job["attempts"], &job["lease_owner"]),
        (&json!(0), &Value::Null)
    );
    tokio::time::sleep(Duration::from_millis(1_300)).await;
    assert_eq!((service.times("import"), service.times("text")), (1, 1));
    // The other module keeps working.
    service.slow.open.add_permits(1);
    service.until("text", "completed").await;

    service.toggles.set_off(&json!([]));
    service.worker.refresh_modules();
    service.inside("import", 2).await;
    let job = service.job("import").await;
    assert_eq!(job["attempts"], json!(1));
    service.slow.open.add_permits(1);
    service.until("import", "completed").await;
    assert_eq!(service.times("import"), 2);
    service.worker.stop().await;
    assert_eq!(service.worker.status().state, "stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_waits_for_the_jobs_and_leaves_them_for_later() {
    let service = Service::new();
    service.worker.start();
    for at in 0..14 {
        service.add(&format!("j{at}"), "process", "{}").await;
    }
    let start = Instant::now();
    while service.worker.status().running < 10 {
        assert!(start.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(service.worker.status().running, 10);
    service.worker.stop().await;
    let query = "SELECT state,count(*) AS n,max(attempts) AS a,count(lease_owner) AS owned FROM \
                 jobs GROUP BY state ORDER BY state";
    let rows = service.context.db.query(query, vec![]).await.unwrap();
    let expected = json!([
        { "state": "queued", "n": 4, "a": 0, "owned": 0 },
        { "state": "waiting", "n": 10, "a": 1, "owned": 0 }
    ]);
    assert_eq!(jsons(&rows).unwrap().to_serde(), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_loop_survives_a_module_that_breaks_and_one_that_waits() {
    let service = Service::new();
    service.worker.start();
    service
        .add("broken", "process", r#"{"what":"break"}"#)
        .await;
    let job = service.until("broken", "waiting").await;
    let message = "No se pudo completar el trabajo; revisá disponibilidad y configuración de la \
                   fuente";
    assert_eq!(
        (&job["error"], &job["attempts"]),
        (&json!(message), &json!(1))
    );
    service.add("later", "process", r#"{"what":"later"}"#).await;
    let job = service.until("later", "waiting").await;
    assert_eq!((&job["error"], &job["attempts"]), (&Value::Null, &json!(0)));
    service.slow.open.add_permits(1);
    service.add("after", "process", "{}").await;
    service.until("after", "completed").await;
    let seen = service.notices.seen.lock().unwrap().clone();
    assert!(seen.contains(&"memory-status") && seen.contains(&"sharing"));
    let status = service.worker.status();
    assert_eq!(status.last_error(), None);
    service.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_a_job_wakes_the_one_that_waited_for_it() {
    let service = Service::new();
    service.worker.start();
    // Its module is not in this build.
    service.add("absent", "dedupe_people", "{}").await;
    // Two recordings never run together.
    for at in 0..14 {
        service.add(&format!("m{at}"), "media", "{}").await;
    }
    for at in 0..14 {
        let id = format!("m{at}");
        service.inside(&id, 1).await;
        assert_eq!(service.worker.status().running, 1);
        service.slow.open.add_permits(1);
        service.until(&id, "completed").await;
    }
    assert_eq!(service.job("absent").await["state"], "queued");
    service.worker.stop().await;
}
