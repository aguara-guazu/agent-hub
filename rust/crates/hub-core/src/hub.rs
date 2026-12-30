//! What the routes share.

use std::fmt::Display;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hub_contracts::catalog::CATALOG_RESTORE_WINDOW_MS;
use hub_contracts::core::OrgRole;
use hub_contracts::{ContractError, Secret};
use hub_gateway::secrets::SecretResolver;
use hub_js::iso_string;
use hub_mcp::oauth::OAuthStore;
use hub_memory::error::{Error, Result};
use hub_memory::log::Log;
use hub_memory::service::Memory;
use hub_memory::{Clock, SystemClock};
use tokio::runtime::Handle;

use crate::catalog::probe::Prober;
use crate::catalog::{self, factory, starter};
use crate::routes::Pending;
use crate::session::{NO_PASSWORD, Signer};
use crate::store::{NewUser, Sql, Store, User};
use crate::upstream::Upstream;

pub struct Config {
    /// File of `hub.db`.
    pub database: PathBuf,
    /// Signs the sessions of the person.
    pub session_secret: String,
    pub session_seconds: u64,
    pub oauth_directory: PathBuf,
    /// Where the browser comes back to after an authorization.
    pub oauth_redirect_url: String,
    pub hostname: String,
    /// The account of the system, that owns the hub.
    pub user_name: String,
    /// The longest a daemon waits for a change of policy.
    pub long_poll: Duration,
    /// What the desktop presents to open the session of the person.
    pub bootstrap_token: Option<Secret>,
    /// What its updater presents.
    pub update_secret: Option<Secret>,
    /// Where the servers of the catalog have their credentials.
    pub secrets: Arc<SecretResolver>,
    pub log: Arc<Log>,
}

pub struct Hub {
    pub store: Store,
    pub signer: Signer,
    pub oauth: OAuthStore,
    pub prober: Prober,
    /// The authorizations that wait for the browser.
    pub(crate) authorizing: Pending,
    pub memory: Memory,
    /// The tools of the catalog, for what the hub does on its own.
    pub upstream: Arc<Upstream>,
    pub config: Config,
    /// Id of the person this hub belongs to.
    pub owner: String,
}

/// The person of this hub, added the first time.
fn local_owner(sql: &Sql<'_>, config: &Config) -> Result<User> {
    let organization = match sql.organization_by_slug("local")? {
        Some(organization) => organization.id,
        None => sql.insert_organization("local", "Local")?,
    };
    if let Some(owner) = sql.first_user_of_org(&organization)? {
        return Ok(owner);
    }
    let or = |text: &str, other: &str| if text.is_empty() { other } else { text }.to_owned();
    let name = or(&config.user_name, "local");
    let id = sql.insert_user(NewUser {
        organization_id: &organization,
        email: &format!("{name}@{}", or(&config.hostname, "localhost")),
        full_name: &name,
        password_hash: NO_PASSWORD,
        org_role: OrgRole::Owner,
    })?;
    Ok(sql.user(&id)?.ok_or_else(ContractError::internal)?)
}

/// Deletes for good what can no longer be recovered.
pub fn purge(store: &Store, log: &Log) -> Result<()> {
    let window = i64::try_from(CATALOG_RESTORE_WINDOW_MS).unwrap_or(i64::MAX);
    let before = iso_string(SystemClock.now_ms().saturating_sub(window)).unwrap_or_default();
    let (servers, skills) = store.work(|sql| sql.purge_deleted(&before))?;
    if servers + skills > 0 {
        let line = format!("[catalog] purga de borrados: {servers} servers, {skills} skills");
        log.write(&line, "");
    }
    Ok(())
}

fn add_starter(sql: &Sql<'_>, owner: &str, log: &Log) -> Result<()> {
    let added = starter::apply(sql, owner)?;
    if !added.is_empty() {
        let line = format!("[starter] catálogo inicial: {}", added.join(", "));
        log.write(&line, "");
    }
    if factory::apply_agent_hub(sql, owner)? {
        log.write("[starter] skill agent-hub al día", "");
    }
    Ok(())
}

impl Hub {
    /// The person only learns that something failed; the log says what.
    pub fn broken(&self, what: &str, error: &dyn Display) -> Error {
        self.config
            .log
            .write(&error.to_string(), &format!("[{what}] "));
        ContractError::internal().into()
    }

    /// `memory` makes the memory, not opened, with the switches of the store.
    pub fn open(
        config: Config,
        memory: impl FnOnce(&Store, Arc<Upstream>) -> Memory,
    ) -> Result<Self> {
        let store = Store::open(&config.database)?;
        let oauth = OAuthStore::new(&config.oauth_directory);
        let accounts = oauth.clone();
        store.on_server_purged(move |server| {
            let (accounts, server) = (accounts.clone(), server.to_owned());
            // The databases are only used within the runtime.
            if let Ok(runtime) = Handle::try_current() {
                runtime.spawn(async move { accounts.delete(&server).await });
            }
        });
        purge(&store, &config.log)?;
        let owner = store.work(|sql| local_owner(sql, &config))?;
        let upstream = Upstream::new(&store, &owner.id, &oauth, &config.secrets);
        let upstream = Arc::new(upstream);
        let memory = memory(&store, upstream.clone());
        Ok(Self {
            signer: Signer::new(&config.session_secret, config.session_seconds),
            prober: Prober {
                accounts: oauth.clone(),
                redirect_url: config.oauth_redirect_url.clone(),
                secrets: config.secrets.clone(),
            },
            authorizing: Pending::default(),
            oauth,
            owner: owner.id,
            store,
            memory,
            upstream,
            config,
        })
    }

    /// Puts in the catalog what comes with the program: the memory, and the servers and the skill
    /// of `starter`.
    pub fn stock(&self, starter: bool) -> Result<()> {
        let base = url::Url::parse(&self.config.oauth_redirect_url);
        let base = base.map_err(|_| ContractError::internal())?.origin();
        let url = format!("{}/api/memory/mcp", base.ascii_serialization());
        let credential = self.memory.credential()?;
        self.store.work(|sql| {
            if starter {
                add_starter(sql, &self.owner, &self.config.log)?;
            }
            catalog::memory::register(sql, &self.owner, &url, &credential.reference)
        })
    }

    /// Ends the open memory, and then the database that has its switches.
    pub async fn close(&self) -> Result<()> {
        let memory = self.memory.close().await;
        self.upstream.close().await;
        self.store.close()?;
        Ok(memory?)
    }
}
