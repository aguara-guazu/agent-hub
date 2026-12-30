//! The memory database: one writer thread, up to two reader threads and the originals lock.
//!
//! A transaction is a closure that runs to completion on the thread that owns its connection. It
//! reaches the database through [`Transaction`]; calling [`Database`] from inside one is refused.

use crate::engine::{DEFAULT_BUSY_TIMEOUT, Engine, Role};
use crate::functions::locked;
use crate::gate::acquire_data_open_permit;
use crate::locks::{
    Admission, DataHandleProvider, LockOptions, Registration, SharedLock, acquire_file_lock,
    acquire_shared_lock, admission_for_lock, register_data_handle_provider,
};
use crate::migrations::{
    MigrationOptions, VersionState, compact_change_batch, migrate_engine, migrate_file,
    migration_count, migration_error, read_versions, validate_versions,
};
use crate::paths::{
    FileIdentity, database_file_identity, database_lock_path, verify_database_identity,
};
use crate::pending::{self, Pending};
use crate::restore::restore_state_block;
use crate::value::{Param, Row};
use crate::{Error, Result, durable};
use std::cell::{Cell, RefCell};
use std::io::ErrorKind;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MEMORY: &str = ":memory:";

thread_local! {
    /// Database whose connection the current thread owns.
    static OWNER: Cell<u64> = const { Cell::new(0) };
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
}

/// Commit hooks may queue work, but waiting for it from a database thread could never end.
pub(crate) fn in_commit_hook() -> bool {
    IN_HOOK.get()
}

#[derive(Debug, Clone, Copy)]
pub struct DatabaseOptions {
    pub readers: usize,
    pub busy_timeout: Duration,
}

impl Default for DatabaseOptions {
    fn default() -> Self {
        Self {
            readers: 2,
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
        }
    }
}

type Job = Box<dyn FnOnce(Result<&Engine>) + Send>;

/// One connection on its own thread; jobs run in the order they were sent.
struct Lane {
    jobs: Option<Sender<Job>>,
    thread: Option<JoinHandle<()>>,
    waiting: Arc<AtomicUsize>,
    /// Set once the connection is open.
    opened: Arc<AtomicBool>,
}

impl Lane {
    fn start(
        owner: u64,
        file: PathBuf,
        role: Role,
        busy_timeout: Duration,
        identity: Option<FileIdentity>,
        after: Option<Pending<()>>,
    ) -> Result<Self> {
        let (jobs, inbox) = channel::<Job>();
        let waiting = Arc::new(AtomicUsize::new(0));
        let count = waiting.clone();
        let opened = Arc::new(AtomicBool::new(false));
        let ready = opened.clone();
        let thread = thread::Builder::new()
            .name(format!("hub-store-{role:?}").to_ascii_lowercase())
            .stack_size(hub_js::JSON_THREAD_STACK)
            .spawn(move || {
                OWNER.set(owner);
                // Opened by the first job, so that a reader never precedes the writer.
                let mut engine = None;
                // A failure of the lane waited for surfaces when this one opens.
                if let Some(after) = after {
                    let _ = after.wait();
                }
                for job in inbox {
                    if engine.is_none() {
                        let opened = identity
                            .as_ref()
                            .map_or(Ok(()), verify_database_identity)
                            .and_then(|()| Engine::open(&file, role, busy_timeout));
                        match opened {
                            Ok(opened) => {
                                engine = Some(opened);
                                ready.store(true, Ordering::Release);
                            }
                            Err(error) => {
                                job(Err(error));
                                count.fetch_sub(1, Ordering::AcqRel);
                                continue;
                            }
                        }
                    }
                    if let Some(engine) = &engine {
                        job(Ok(engine));
                    }
                    count.fetch_sub(1, Ordering::AcqRel);
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
            waiting,
            opened,
        })
    }

    fn submit<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Engine) -> Result<T> + Send + 'static,
    ) -> Pending<T> {
        let (promise, result) = pending::channel();
        let job: Job = Box::new(move |engine| {
            let outcome = engine.and_then(|engine| {
                catch_unwind(AssertUnwindSafe(|| work(engine))).unwrap_or_else(|_| {
                    let _ = engine.exec("ROLLBACK");
                    Err(Error::rejected("database_job_panicked"))
                })
            });
            promise.complete(outcome);
        });
        self.waiting.fetch_add(1, Ordering::AcqRel);
        if let Some(jobs) = &self.jobs {
            // A closed lane drops the job, which reports the closure to the caller.
            let _ = jobs.send(job);
        }
        result
    }

    /// Lets queued work finish and closes the connection.
    fn close(mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            // The last handle may be dropped by a job of this very lane.
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

type Hooks = RefCell<Vec<Box<dyn FnOnce()>>>;

/// The handle a transaction closure works through.
pub struct Transaction<'a> {
    engine: &'a Engine,
    savepoints: Cell<u32>,
    after_commit: Hooks,
}

impl Transaction<'_> {
    pub fn query(&self, sql: &str, params: &[Param]) -> Result<Vec<Row>> {
        self.engine.query(sql, params)
    }

    pub fn batches(
        &self,
        sql: &str,
        params: &[Param],
        size: usize,
        each: impl FnMut(Vec<Row>) -> Result<()>,
    ) -> Result<()> {
        self.engine.batches(sql, params, size, each)
    }

    pub fn many(&self, sql: &str, rows: &[Vec<Param>]) -> Result<usize> {
        self.engine.many(sql, rows)
    }

    /// Compresses one batch of the values of old changes; the result is the number of rows read.
    pub fn compact_changes(&self) -> Result<usize> {
        compact_change_batch(self.engine)
    }

    /// Runs after the outermost commit; a rollback discards it.
    pub fn after_commit(&self, hook: impl FnOnce() + 'static) {
        self.after_commit.borrow_mut().push(Box::new(hook));
    }

    /// A nested transaction: its failure undoes only its own statements and hooks.
    pub fn savepoint<T>(&self, work: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let number = self.savepoints.get() + 1;
        self.savepoints.set(number);
        let mark = self.after_commit.borrow().len();
        self.engine.exec(&format!("SAVEPOINT sp{number}"))?;
        let result = work(self).and_then(|value| {
            self.engine.exec(&format!("RELEASE sp{number}"))?;
            Ok(value)
        });
        if result.is_err() {
            self.after_commit.borrow_mut().truncate(mark);
            // The original failure is reported even if the rollback fails too.
            let _ = self
                .engine
                .exec(&format!("ROLLBACK TO sp{number}; RELEASE sp{number}"));
        }
        result
    }
}

fn transaction<T>(
    engine: &Engine,
    begin: &str,
    work: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    engine.exec(begin)?;
    let handle = Transaction {
        engine,
        savepoints: Cell::new(0),
        after_commit: Hooks::default(),
    };
    let result = work(&handle).and_then(|value| {
        engine.exec("COMMIT")?;
        Ok(value)
    });
    match result {
        Ok(value) => {
            let mut failed = false;
            let owner = OWNER.replace(0);
            IN_HOOK.set(true);
            for hook in handle.after_commit.take() {
                failed |= catch_unwind(AssertUnwindSafe(hook)).is_err();
            }
            IN_HOOK.set(false);
            OWNER.set(owner);
            if failed {
                return Err(Error::rejected("after_commit_failed"));
            }
            Ok(value)
        }
        Err(error) => {
            let _ = engine.exec("ROLLBACK");
            Err(error)
        }
    }
}

/// Whether a statement may run on a reader connection.
fn read_only(sql: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut words = sql.split(|c: char| !word(c)).filter(|w| !w.is_empty());
    let starts = sql
        .trim_start()
        .split(|c: char| !word(c))
        .next()
        .is_some_and(|first| {
            first.eq_ignore_ascii_case("select") || first.eq_ignore_ascii_case("with")
        });
    starts
        && !words.any(|w| {
            ["insert", "update", "delete", "replace"]
                .iter()
                .any(|write| w.eq_ignore_ascii_case(write))
        })
}

#[derive(Default)]
struct State {
    writer: Option<Arc<Lane>>,
    readers: Vec<Arc<Lane>>,
    lease: Option<SharedLock>,
    identity: Option<FileIdentity>,
    registration: Option<Registration>,
    suspended: bool,
    restart_required: bool,
    closed: bool,
}

struct Inner {
    id: u64,
    file: PathBuf,
    lock_path: Option<PathBuf>,
    options: DatabaseOptions,
    state: Mutex<State>,
    originals: Mutex<()>,
}

fn create_private(path: &Path) -> Result<()> {
    match durable::create_new(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

impl Inner {
    fn directory(&self) -> &Path {
        self.file.parent().unwrap_or(Path::new("."))
    }

    /// Takes the shared data lock and prepares the files. The state is not locked meanwhile:
    /// the lock may wait for its holder.
    fn lease(&self) -> Result<Option<SharedLock>> {
        let Some(lock_path) = &self.lock_path else {
            return Ok(None);
        };
        let lease = acquire_shared_lock(lock_path, LockOptions::default())?;
        if let Some(reason) = restore_state_block(&self.file)? {
            return Err(Error::rejected(format!("restore_open_blocked:{reason}")));
        }
        // SQLite gives -wal and -shm the mode of the database: start private.
        for path in [self.file.clone(), self.directory().join("memory.lock")] {
            create_private(&path)?;
        }
        Ok(Some(lease))
    }

    /// Pins or verifies the identity of the file and keeps the lease.
    fn admit(&self, state: &mut State, lease: Option<SharedLock>) -> Result<()> {
        let Some(lock_path) = &self.lock_path else {
            return Ok(());
        };
        match &state.identity {
            Some(identity) => verify_database_identity(identity)?,
            None => {
                let identity = database_file_identity(&self.file)?;
                if database_lock_path(&identity.path)? != *lock_path {
                    return Err(Error::rejected("database_identity_changed"));
                }
                state.identity = Some(identity);
            }
        }
        state.lease = lease;
        state.suspended = false;
        Ok(())
    }

    fn check(&self, state: &State) -> Result<()> {
        if state.restart_required {
            return Err(Error::unavailable("restart_required"));
        }
        if let Some(lock_path) = &self.lock_path {
            let admission = admission_for_lock(lock_path)?;
            if admission != Admission::Open {
                return Err(admission.error());
            }
        }
        if state.suspended {
            return Err(Error::unavailable("database_suspended"));
        }
        if state.closed {
            return Err(Error::rejected("La base de memoria se cerró"));
        }
        Ok(())
    }

    fn start(&self, state: &State, role: Role, after: Option<Pending<()>>) -> Result<Arc<Lane>> {
        let path = state
            .identity
            .as_ref()
            .map_or_else(|| self.file.clone(), |identity| identity.path.clone());
        let lane = Lane::start(
            self.id,
            path,
            role,
            self.options.busy_timeout,
            state.identity.clone(),
            after,
        )?;
        Ok(Arc::new(lane))
    }

    fn writer(&self, state: &mut State) -> Result<Arc<Lane>> {
        if let Some(writer) = &state.writer {
            return Ok(writer.clone());
        }
        let writer = self.start(state, Role::Writer, None)?;
        state.writer = Some(writer.clone());
        Ok(writer)
    }

    /// The least busy reader; a second one starts only when the first has work queued.
    fn reader(&self, state: &mut State) -> Result<Arc<Lane>> {
        let writer = self.writer(state)?;
        // A private in-memory database is a single connection.
        if self.lock_path.is_none() || self.options.readers == 0 {
            return Ok(writer);
        }
        let idle = state
            .readers
            .iter()
            .min_by_key(|lane| lane.waiting.load(Ordering::Acquire))
            .cloned();
        match idle {
            Some(lane)
                if lane.waiting.load(Ordering::Acquire) == 0
                    || state.readers.len() >= self.options.readers =>
            {
                Ok(lane)
            }
            _ => {
                // The writer creates the WAL file and the schema before a reader opens. The
                // reader's own thread waits for it: nothing waits while the state is locked.
                let after =
                    (!writer.opened.load(Ordering::Acquire)).then(|| writer.submit(|_| Ok(())));
                let lane = self.start(state, Role::Reader, after)?;
                state.readers.push(lane.clone());
                Ok(lane)
            }
        }
    }

    /// Closes every connection without holding the state lock while their queues drain. The
    /// caller has already closed admission and releases the lease afterwards.
    fn close_lanes(&self) {
        let lanes: Vec<Arc<Lane>> = {
            let mut state = locked(&self.state);
            let writer = state.writer.take();
            state.readers.drain(..).chain(writer).collect()
        };
        for lane in lanes {
            // A caller that still holds a lane finishes its submission first.
            let mut shared = lane;
            loop {
                match Arc::try_unwrap(shared) {
                    Ok(lane) => break lane.close(),
                    Err(again) => shared = again,
                }
                thread::yield_now();
            }
        }
    }
}

struct Provider(Weak<Inner>);

impl DataHandleProvider for Provider {
    fn suspend(&self) -> Result<bool> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(false);
        };
        {
            let mut state = locked(&inner.state);
            if state.closed || (state.suspended && state.lease.is_none()) {
                return Ok(false);
            }
            state.suspended = true;
        }
        inner.close_lanes();
        locked(&inner.state).lease = None;
        Ok(true)
    }

    fn resume(&self) -> Result<()> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let settled = |state: &State| {
            state.closed || state.restart_required || (!state.suspended && state.lease.is_some())
        };
        if settled(&locked(&inner.state)) {
            return Ok(());
        }
        let lease = inner.lease();
        let mut state = locked(&inner.state);
        if settled(&state) {
            return Ok(());
        }
        lease
            .and_then(|lease| inner.admit(&mut state, lease))
            .inspect_err(|_| {
                state.restart_required = true;
                state.suspended = true;
            })
    }

    fn restart_required(&self) {
        if let Some(inner) = self.0.upgrade() {
            let mut state = locked(&inner.state);
            state.restart_required = true;
            state.suspended = true;
        }
    }
}

/// A cheap handle; clones share the connections, which close with [`Database::close`] or when the
/// last clone is dropped.
#[derive(Clone)]
pub struct Database(Arc<Inner>);

impl Database {
    fn connect(file: &Path, options: DatabaseOptions) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let lock_path = if file == Path::new(MEMORY) {
            None
        } else {
            Some(database_lock_path(file)?)
        };
        let database = Self(Arc::new(Inner {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            file: file.to_path_buf(),
            lock_path: lock_path.clone(),
            options,
            state: Mutex::default(),
            originals: Mutex::default(),
        }));
        if let Some(lock_path) = lock_path {
            let lease = database.0.lease()?;
            database.0.admit(&mut locked(&database.0.state), lease)?;
            let provider = Arc::new(Provider(Arc::downgrade(&database.0)));
            let registration = register_data_handle_provider(&lock_path, provider)?;
            locked(&database.0.state).registration = Some(registration);
        }
        Ok(database)
    }

    /// Opens the memory database, migrating it first when its schema is behind. A newer schema is
    /// refused without being modified.
    pub fn open(file: &Path, options: DatabaseOptions) -> Result<Self> {
        let migration = MigrationOptions {
            quick_check: true,
            ..MigrationOptions::default()
        };
        if file == Path::new(MEMORY) {
            let database = Self::connect(file, options)?;
            database
                .on_writer(move |engine| migrate_engine(engine, migration))
                .wait()?;
            return Ok(database);
        }
        let probe = || -> Result<VersionState> {
            let _permit = acquire_data_open_permit(file)?;
            validate_versions(&read_versions(file)?)
        };
        if file.exists() && probe()? == VersionState::Current {
            return Self::connect(file, options);
        }
        // Keeps every process from opening the database while another one migrates it.
        let directory = file.parent().unwrap_or(Path::new("."));
        let _startup = acquire_file_lock(
            &directory.join("backups").join(".migration.lock"),
            LockOptions::with_timeout(migration.timeout),
        )
        .map_err(migration_error)?;
        if probe()? == VersionState::Pending {
            migrate_file(file, migration)?;
        }
        let database = Self::connect(file, options)?;
        database.verify_schema().wait()?;
        Ok(database)
    }

    fn verify_schema(&self) -> Pending<()> {
        self.on_writer(|engine| {
            let rows = engine.query("SELECT version FROM schema_versions ORDER BY version", &[])?;
            let expected = (1..=migration_count()).map(|version| Some(version as f64));
            if !rows.iter().map(|row| row.number("version")).eq(expected) {
                return Err(Error::rejected("memory_migration_failed"));
            }
            Ok(())
        })
    }

    pub fn file(&self) -> &Path {
        &self.0.file
    }

    pub fn directory(&self) -> &Path {
        self.0.directory()
    }

    fn lane(&self, writing: bool) -> Result<Arc<Lane>> {
        if OWNER.get() == self.0.id {
            return Err(Error::rejected("database_reentrant"));
        }
        let mut state = locked(&self.0.state);
        self.0.check(&state)?;
        if writing {
            self.0.writer(&mut state)
        } else {
            self.0.reader(&mut state)
        }
    }

    fn submit<T: Send + 'static>(
        &self,
        writing: bool,
        work: impl FnOnce(&Engine) -> Result<T> + Send + 'static,
    ) -> Pending<T> {
        match self.lane(writing) {
            Ok(lane) => lane.submit(work),
            Err(error) => Pending::failed(error),
        }
    }

    fn on_writer<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Engine) -> Result<T> + Send + 'static,
    ) -> Pending<T> {
        self.submit(true, work)
    }

    /// One statement, on a reader when it cannot write.
    pub fn query(&self, sql: impl Into<String>, params: Vec<Param>) -> Pending<Vec<Row>> {
        let sql = sql.into();
        self.submit(!read_only(&sql), move |engine| engine.query(&sql, &params))
    }

    /// Integrity checks read without queueing behind the writer.
    pub fn query_reader(&self, sql: impl Into<String>, params: Vec<Param>) -> Pending<Vec<Row>> {
        let sql = sql.into();
        self.submit(false, move |engine| engine.query(&sql, &params))
    }

    /// Startup reconciliation reads through the writer, before any reader opens.
    pub fn query_writer(&self, sql: impl Into<String>, params: Vec<Param>) -> Pending<Vec<Row>> {
        let sql = sql.into();
        self.on_writer(move |engine| engine.query(&sql, &params))
    }

    /// A `BEGIN IMMEDIATE` transaction on the writer.
    pub fn write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Pending<T> {
        self.on_writer(move |engine| transaction(engine, "BEGIN IMMEDIATE", work))
    }

    /// A transaction with one snapshot on a reader.
    pub fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Pending<T> {
        self.submit(false, move |engine| transaction(engine, "BEGIN", work))
    }

    /// Statements outside any transaction on the writer.
    pub fn execute(&self, sql: impl Into<String>) -> Pending<()> {
        let sql = sql.into();
        self.on_writer(move |engine| engine.exec(&sql))
    }

    /// Releases the page caches of every open connection.
    pub fn shrink_memory(&self) {
        let lanes: Vec<Arc<Lane>> = {
            let state = locked(&self.0.state);
            state.writer.iter().chain(&state.readers).cloned().collect()
        };
        for lane in lanes {
            drop(lane.submit(|engine| engine.exec("PRAGMA shrink_memory")));
        }
    }

    /// Serializes original-file IO with the database changes that reference it, across processes.
    /// It is entered before any transaction, never from inside one.
    pub fn with_originals<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        if OWNER.get() == self.0.id {
            return Err(Error::rejected("database_reentrant"));
        }
        if self.0.lock_path.is_none() {
            return work();
        }
        let _turn = locked(&self.0.originals);
        self.0.check(&locked(&self.0.state))?;
        // A reserved lock on a dedicated file, which the system releases if the process dies.
        let lock = rusqlite::Connection::open(self.directory().join("memory.lock"))?;
        lock.busy_timeout(Duration::ZERO)?;
        loop {
            match lock.execute_batch("BEGIN IMMEDIATE").map_err(Error::from) {
                Ok(()) => break,
                Err(error) if error.sqlite_code() == Some(5) => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(error),
            }
        }
        work()
    }

    /// Consistent single-file copy of the live database, WAL included.
    pub fn snapshot(&self, target: &Path) -> Pending<()> {
        let target = target.to_string_lossy().into_owned();
        self.submit(false, move |engine| {
            // `VACUUM INTO` only reads the live database, but `query_only` rejects it.
            engine.exec("PRAGMA query_only=OFF")?;
            let copied = engine.query("VACUUM INTO $1", &[target.into()]);
            engine.exec("PRAGMA query_only=ON")?;
            copied.map(drop)
        })
    }

    /// Waits for queued work, closes the connections and releases the data lock.
    pub fn close(&self) {
        locked(&self.0.state).closed = true;
        self.0.close_lanes();
        let mut state = locked(&self.0.state);
        state.lease = None;
        state.registration = None;
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.close_lanes();
    }
}
