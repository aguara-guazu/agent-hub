//! How a server of the catalog is reached. The probe of the hub goes the same way as the gateway,
//! so that a server cannot answer one and fail with the other.

use std::io;
use std::sync::Arc;

use hub_contracts::Secret;
use hub_mcp::child::{self, ChildServer, Errors};
use hub_mcp::http::{self, AuthProvider, HttpOptions, InvalidHeader, RetryBudget};
use hub_mcp::network;
use hub_mcp::oauth::{AUTH_OAUTH, OAuthError, OAuthStore, Provider, ProviderOptions};
use hub_mcp::transport::Channels;

use crate::platform::child_env;
use crate::secrets::{SecretError, SecretResolver};
use crate::spec::UpstreamSpec;

/// Why a server could not even be tried.
#[derive(Debug)]
pub enum Unreachable {
    Secret(SecretError),
    /// The command did not start.
    Start(io::Error),
    InvalidUrl,
    NoHttpClient,
    /// There is nowhere to read the authorized accounts from.
    NoAccounts,
    /// Nobody authorized the account yet.
    Unauthorized,
    Account(OAuthError),
    Header(InvalidHeader),
}

/// The accounts that the console authorized.
#[derive(Clone, Copy)]
pub struct Accounts<'a> {
    pub store: Option<&'a OAuthStore>,
    pub redirect_url: &'a str,
}

fn pairs(all: &[(String, String)]) -> impl Iterator<Item = (&str, &str)> {
    all.iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
}

/// Starts the process of a stdio server. It may wait for the keychain of the system.
pub fn start(
    spec: &UpstreamSpec,
    resolver: &SecretResolver,
    errors: Errors,
) -> Result<(Channels, ChildServer), Unreachable> {
    let secrets = resolver
        .resolve_env(pairs(&spec.secret_refs))
        .map_err(Unreachable::Secret)?;
    let own = spec.env.iter();
    let own = own.map(|(name, value)| (name.clone(), Some(value.clone())));
    let secrets = secrets
        .into_iter()
        .map(|(name, value)| (name, Some(value.expose().to_owned())));
    let environment = child_env(own.chain(secrets));
    let cwd = Some(spec.cwd.as_str()).filter(|cwd| !cwd.is_empty());
    child::spawn(&spec.command, &spec.args, environment, cwd, errors).map_err(Unreachable::Start)
}

/// Prepares the requests to an HTTP server. With `retry` it is the hub of this computer, whose
/// restarts are waited out.
///
/// The authorized account is used and renewed; nothing is registered nor opened here.
pub fn remote(
    spec: &UpstreamSpec,
    resolver: &SecretResolver,
    accounts: Accounts<'_>,
    retry: Option<RetryBudget>,
) -> Result<Channels, Unreachable> {
    let secrets = resolver
        .resolve_headers(pairs(&spec.secret_refs))
        .map_err(Unreachable::Secret)?;
    // A secret replaces the literal header of the same name.
    let literal = spec
        .headers
        .iter()
        .filter(|(name, _)| !secrets.iter().any(|(secret, _)| secret == name));
    let mut headers: Vec<_> = literal
        .map(|(name, value)| (name.clone(), Secret::new(value.as_str())))
        .collect();
    headers.extend(secrets);
    if reqwest::Url::parse(&spec.url).is_err() {
        return Err(Unreachable::InvalidUrl);
    }
    let remote = network::remote_client().map_err(|_| Unreachable::NoHttpClient)?;
    let auth = match spec.auth == AUTH_OAUTH {
        false => None,
        true => {
            let store = accounts.store.ok_or(Unreachable::NoAccounts)?;
            let id = match spec.id.is_empty() {
                true => &spec.slug,
                false => &spec.id,
            };
            let account = |error| Unreachable::Account(OAuthError::Store(error));
            if !store.has_tokens(id).map_err(account)? {
                return Err(Unreachable::Unauthorized);
            }
            let copied = headers.iter();
            let copied = copied.map(|(name, value)| (name.clone(), Secret::new(value.expose())));
            let provider = Provider::new(ProviderOptions {
                store: store.clone(),
                server_id: id.clone(),
                server_url: spec.url.clone(),
                redirect_url: accounts.redirect_url.to_owned(),
                interactive: false,
                client: remote.clone(),
                headers: copied.collect(),
            });
            let provider = provider.map_err(Unreachable::Header)?;
            Some(Arc::new(provider) as Arc<dyn AuthProvider>)
        }
    };
    let client = match retry {
        Some(_) => network::loopback_client().map_err(|_| Unreachable::NoHttpClient)?,
        None => remote,
    };
    http::connect(HttpOptions {
        client,
        url: spec.url.clone(),
        headers,
        auth,
        retry,
    })
    .map_err(Unreachable::Header)
}
