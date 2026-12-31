//! What a product module declares and answers.

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::LazyLock;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::Schema;
use hub_js::JsValue;
use serde_json::Value;

use crate::caller::{AgentContext, Caller};
use crate::cancel::Cancel;
use crate::error::{Error, refusal};

pub type Reply<'a, T, E = ContractError> = Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;

/// A folder of the service. Whether it is on is answered by [`crate::Registry`] alone, before any
/// of these is called.
pub trait Module: Send + Sync {
    fn operations(&self) -> &'static [Operation] {
        &[]
    }

    /// Prefixes whose unknown names this module answers itself.
    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn routes(&self) -> &'static [Route] {
        &[]
    }

    fn jobs(&self) -> &'static [&'static str] {
        &[]
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue>;

    /// Credential of a route with [`Access::Module`], checked before the switches.
    fn authorize<'a>(&'a self, _route: &'static Route, _request: &'a Request) -> Reply<'a, ()> {
        Box::pin(async { Err(ContractError::internal()) })
    }

    /// `route` is one of [`Module::routes`].
    fn handle(&self, _route: &'static Route, _request: Request) -> Reply<'_, Response> {
        Box::pin(async { Err(ContractError::internal()) })
    }

    fn run_job<'a>(&'a self, _job: &'a Job, _run: &'a dyn JobRun) -> Reply<'a, JobEnd, JobFailure> {
        Box::pin(async { Err(ContractError::internal().into()) })
    }

    /// Modules without which [`Module::schedule`] is not called.
    fn schedule_requires(&self) -> &'static [ModuleId] {
        &[ModuleId::Memory]
    }

    /// Queues what is due and returns the next instant of interest, in Unix milliseconds.
    fn schedule(&self) -> Reply<'_, Option<i64>> {
        Box::pin(async { Ok(None) })
    }

    /// Before the first call: puts in order what a cut left halfway. A failure keeps the memory
    /// closed.
    fn prepare(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    /// Once the hub attends: starts what runs in the background.
    fn start(&self) {}

    /// Half a minute after the start: the cleaning nobody waits for.
    fn tidy(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    /// What a stop of the hub would lose or repeat, besides the jobs of the queue.
    fn busy(&self) -> Reply<'_, Busy> {
        Box::pin(async { Ok(Busy::default()) })
    }

    /// Stops what writes on its own, until [`Module::resume`]. Both can be called twice.
    fn pause(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn resume(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    /// What an agent has to know besides the `result` of an operation it called with `raw`.
    fn notice<'a>(
        &'a self,
        _operation: &'a str,
        _raw: Option<&'a JsValue>,
        _result: &'a JsValue,
        _agent: Option<&'a AgentContext>,
    ) -> Reply<'a, Option<JsValue>> {
        Box::pin(async { Ok(None) })
    }

    /// After a switch moved: starts or stops what runs in the background.
    fn modules_changed(&self, _changed: ModuleId) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Busy {
    /// Agents of the fleet that are alive.
    pub fleet: usize,
    pub work: usize,
}

/// Description and input schema of a tool are in `tools.json`, as 1.0.3 lists them.
#[derive(Clone, Copy)]
pub struct Operation {
    pub name: &'static str,
    /// Validation of the input before the call. Without it the module validates `raw` itself.
    pub input: Option<&'static LazyLock<Schema>>,
    pub read: bool,
    /// Accepts `project_state` and `archive_project_id`.
    pub scoped: bool,
    /// Can leave a queued job claimable.
    pub wakes_jobs: bool,
}

impl Operation {
    pub const fn read(name: &'static str) -> Self {
        Self {
            name,
            input: None,
            read: true,
            scoped: false,
            wakes_jobs: false,
        }
    }

    pub const fn write(name: &'static str) -> Self {
        Self {
            read: false,
            ..Self::read(name)
        }
    }

    pub const fn input(self, schema: &'static LazyLock<Schema>) -> Self {
        Self {
            input: Some(schema),
            ..self
        }
    }

    pub const fn scoped(self) -> Self {
        Self {
            scoped: true,
            ..self
        }
    }

    pub const fn wakes_jobs(self) -> Self {
        Self {
            wakes_jobs: true,
            ..self
        }
    }
}

/// The archived project a read may see. The visibility predicates of the queries receive it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope(pub Option<String>);

#[derive(Clone, Debug)]
pub struct Call {
    pub operation: String,
    /// The arguments as they came, without the ones of the scope.
    pub raw: Option<JsValue>,
    /// `raw` validated with [`Operation::input`]; `Null` when the module validates.
    pub input: Value,
    pub caller: Caller,
    pub scope: Scope,
    pub cancel: Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// The session of the person.
    Session,
    /// The secret of the desktop updater.
    Update,
    /// A credential of the module, checked by [`Module::authorize`].
    Module,
    /// The handler checks a credential of its own, once the module is known to be on.
    Handler,
    /// The return of a browser authorization.
    Open,
}

#[derive(Debug)]
pub struct Route {
    pub method: &'static str,
    /// Template with `:name` parameters.
    pub path: &'static str,
    pub access: Access,
    /// Bytes; `None` is the limit of the server.
    pub body_limit: Option<usize>,
}

impl Route {
    pub const fn new(method: &'static str, path: &'static str, access: Access) -> Self {
        Self {
            method,
            path,
            access,
            body_limit: None,
        }
    }

    pub const fn body_limit(self, bytes: usize) -> Self {
        Self {
            body_limit: Some(bytes),
            ..self
        }
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub params: Vec<(String, String)>,
    /// A repeated key is an array.
    pub query: JsValue,
    /// Lowercase names.
    pub headers: Vec<(String, String)>,
    pub body: Option<JsValue>,
    /// Id of the person, set by [`Access::Session`].
    pub actor: Option<String>,
    pub cancel: Cancel,
}

impl Request {
    pub fn param(&self, name: &str) -> Option<&str> {
        find(&self.params, name)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        find(&self.headers, name)
    }
}

fn find<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let found = pairs.iter().find(|(key, _)| key == name);
    found.map(|(_, value)| value.as_str())
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Empty,
    Json(JsValue),
    Bytes(Vec<u8>),
    /// Sent as it is read.
    File(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Body,
}

impl Response {
    pub fn json(status: u16, value: JsValue) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Body::Json(value),
        }
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

/// For the routes that forbid caching before their handler runs: a refusal becomes a response that
/// keeps the header. A failure of the database stays an error.
pub(crate) fn uncached(result: Result<Response, Error>) -> Result<Response, Error> {
    let response = match result {
        Ok(response) => response,
        Err(Error::Refused(error)) => Response::json(error.status, refusal(&error)),
        Err(failure) => return Err(failure),
    };
    Ok(response.header("Cache-Control", "no-store"))
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: String,
    pub kind: String,
    pub payload: JsValue,
    /// Including the one in course.
    pub attempts: u32,
    pub max_attempts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobEnd {
    Completed,
    /// Back to the queue for this long, without spending the attempt.
    Later(Duration),
}

#[derive(Clone, Debug, Default)]
pub struct JobFailure {
    /// What the person reads, and whether another attempt makes sense. `None` when the job was
    /// interrupted or the failure is not of the memory.
    pub error: Option<Box<ContractError>>,
    /// What the provider asked to wait.
    pub retry_after: Option<Duration>,
    /// For the log.
    pub diagnostic: Option<String>,
}

impl From<ContractError> for JobFailure {
    fn from(error: ContractError) -> Self {
        Self {
            error: Some(Box::new(error)),
            ..Self::default()
        }
    }
}

/// For an operation that a person or an agent waits for: nobody tries again on its own.
impl From<JobFailure> for Error {
    fn from(failure: JobFailure) -> Self {
        let unknown = failure.diagnostic.unwrap_or_default();
        match failure.error {
            Some(error) => Self::Refused(*error),
            None => Self::Store(hub_store::Error::rejected(unknown)),
        }
    }
}

impl From<Error> for JobFailure {
    fn from(error: Error) -> Self {
        match error {
            Error::Refused(error) => error.into(),
            Error::Store(error) => Self {
                diagnostic: Some(error.to_string()),
                ..Self::default()
            },
        }
    }
}

/// The queue as seen from a running job.
pub trait JobRun: Send + Sync {
    /// Merges `value` into the progress. Fails when the job is no longer of this process or one of
    /// its modules was turned off, and then the job is to return.
    fn progress(&self, value: JsValue) -> Reply<'_, (), JobFailure>;
    fn cancel(&self) -> &Cancel;
    /// Fails as [`JobRun::progress`] does. To be called after a long wait and before writing.
    fn check(&self) -> Result<(), JobFailure>;
}
