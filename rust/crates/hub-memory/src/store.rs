//! What the modules ask of the memory, with the locks and the notices each change needs.

use std::fs;
use std::io::ErrorKind;
use std::sync::Arc;

use hub_contracts::ContractError;
use hub_contracts::error::parse;
use hub_contracts::memory::{ENTITY_PATCH, EntityPatch};
use hub_js::JsValue;
use hub_store::Transaction;
use serde_json::Value;

use crate::data::Data;
use crate::error::{Error, Result};
use crate::module::{Call, Reply};
use crate::presence::touch_session;
use crate::projects::archive;
use crate::projects::deletion::{self, Farewell};
use crate::projects::entities::{self, Entity};
use crate::projects::sources::{self, Imported, Prepared};
use crate::sql::{read, read_blocking, write, write_blocking};
use crate::{AgentContext, Context, Records};

#[derive(Clone)]
pub struct Store {
    pub context: Context,
}

impl Store {
    pub fn new(context: Context) -> Self {
        Self { context }
    }

    /// To be called after the commit: whoever is told reads the database again.
    pub fn changed(&self) {
        let signals = &self.context.signals;
        signals.wake_jobs();
        signals.sharing_dirty();
        signals.changed("memory");
    }

    pub async fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        read(&self.context.db, work).await
    }

    /// Commits `work` and tells everyone.
    pub async fn change<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let done = write(&self.context.db, work).await?;
        self.changed();
        Ok(done)
    }

    /// Runs `work` on a thread that may block, while no other process touches the originals.
    pub async fn with_originals<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.clone();
        let locked = move || {
            let db = store.context.db.clone();
            db.with_originals(|| Ok(work(&store)))?
        };
        match tokio::task::spawn_blocking(locked).await {
            Ok(done) => done,
            Err(_) => Err(Error::Store(hub_store::Error::rejected("worker_lost"))),
        }
    }

    pub(crate) fn ingest_locked(
        &self,
        prepared: Prepared,
        actor: &str,
        index_only: bool,
    ) -> Result<Imported> {
        let (directory, actor) = (self.context.directory.clone(), actor.to_owned());
        let imported = write_blocking(&self.context.db, move |sql| {
            sources::ingest(sql, &directory, &prepared, &actor, index_only)
        })?;
        self.changed();
        Ok(imported)
    }

    pub async fn ingest(
        &self,
        raw: Option<&Value>,
        actor: &str,
        index_only: bool,
    ) -> Result<Imported> {
        let (raw, actor) = (raw.cloned(), actor.to_owned());
        self.with_originals(move |store| {
            let prepared = sources::prepare(raw.as_ref())?;
            store.ingest_locked(prepared, &actor, index_only)
        })
        .await
    }

    pub async fn create(&self, raw: Option<&Value>, actor: &str) -> Result<Entity> {
        let (raw, actor) = (raw.cloned(), actor.to_owned());
        self.change(move |sql| entities::create(sql, raw.as_ref(), &actor))
            .await
    }

    /// Changing the text of an imported note adds a version of it.
    pub async fn update(&self, id: &str, raw: Option<&Value>, actor: &str) -> Result<Entity> {
        let input: EntityPatch = parse(&ENTITY_PATCH, raw)?;
        let (id, raw, actor) = (id.to_owned(), raw.cloned(), actor.to_owned());
        let patch = input.data.as_ref().map(Data::from);
        let Some(patch) = patch.filter(|patch| patch.get("text").is_some()) else {
            let work =
                move |sql: &Transaction<'_>| entities::update(sql, &id, raw.as_ref(), &actor);
            return self.change(work).await;
        };
        self.with_originals(move |store| {
            let db = &store.context.db;
            let (directory, note) = (store.context.directory.clone(), id.clone());
            let next = read_blocking(db, move |sql| {
                sources::rewritten(sql, &directory, &note, input.title.as_deref(), &patch)
            })?;
            let (note, author) = (id.clone(), actor.clone());
            let entity = write_blocking(db, move |sql| {
                entities::update(sql, &note, raw.as_ref(), &author)
            })?;
            store.changed();
            let Some(next) = next else {
                return Ok(entity);
            };
            store.ingest_locked(next, &actor, false)?;
            read_blocking(db, move |sql| entities::require_entity(sql, &id, None))
        })
        .await
    }

    /// Deletes an entity and the originals only it used.
    pub async fn delete(&self, entity: &str, others: Arc<dyn Farewell>) -> Result<()> {
        let entity = entity.to_owned();
        self.with_originals(move |store| {
            let work = move |sql: &Transaction<'_>| deletion::delete(sql, &entity, &*others);
            for name in write_blocking(&store.context.db, work)? {
                match fs::remove_file(sources::originals(&store.context.directory).join(name)) {
                    Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
                    _ => {}
                }
            }
            store.changed();
            Ok(())
        })
        .await
    }

    /// Archives a project or brings it back, and tells whether that changed anything.
    pub async fn set_archived(
        &self,
        project: &str,
        raw: Option<&Value>,
    ) -> Result<(JsValue, bool), ContractError> {
        let (project, raw) = (project.to_owned(), raw.cloned());
        let work = move |sql: &Transaction<'_>| archive::set_archived(sql, &project, raw.as_ref());
        Ok(write(&self.context.db, work).await?)
    }
}

impl Records for Store {
    fn read_scope(&self, call: Call) -> Reply<'_, Call> {
        Box::pin(async { Ok(self.read(|sql| archive::read_scope(sql, call)).await?) })
    }

    fn writable<'a>(&'a self, raw: Option<&'a JsValue>) -> Reply<'a, ()> {
        let raw = raw.cloned();
        let work = move |sql: &Transaction<'_>| entities::check_targets(sql, raw.as_ref());
        Box::pin(async { Ok(self.read(work).await?) })
    }

    fn touch_session<'a>(&'a self, agent: &'a AgentContext) -> Reply<'a, ()> {
        let agent = agent.clone();
        let work = move |sql: &Transaction<'_>| touch_session(sql, &agent).map(|_| ());
        Box::pin(async { Ok(write(&self.context.db, work).await?) })
    }
}
