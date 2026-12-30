//! What the routes share.

use std::fmt::Display;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::core::OrgRole;
use hub_gateway::secrets::SecretResolver;
use hub_mcp::oauth::OAuthStore;
use hub_memory::error::{Error, Result};
use hub_memory::log::Log;

use crate::catalog::probe::Prober;
use crate::routes::Pending;
use crate::session::{NO_PASSWORD, Signer};
use crate::store::{NewUser, Sql, Store, User};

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

impl Hub {
    /// The person only learns that something failed; the log says what.
    pub fn broken(&self, what: &str, error: &dyn Display) -> Error {
        self.config
            .log
            .write(&error.to_string(), &format!("[{what}] "));
        ContractError::internal().into()
    }

    pub fn open(config: Config) -> Result<Self> {
        let store = Store::open(&config.database)?;
        let owner = store.work(|sql| local_owner(sql, &config))?;
        let oauth = OAuthStore::new(&config.oauth_directory);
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
            config,
        })
    }
}
