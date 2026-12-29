//! HTTP clients that reach what `fetch` of the 1.0.1 runtime reaches.
//!
//! Measured on Electron 44.3.0: the Mozilla roots plus `NODE_EXTRA_CA_CERTS` (never the system
//! store), the environment proxy only with `NODE_USE_ENV_PROXY=1`, up to 20 redirects that drop
//! `Authorization` on a new origin, HTTP/1.1, and compressed responses.

use std::time::Duration;

use reqwest::header::{ACCEPT_LANGUAGE, HeaderMap, HeaderValue};
use reqwest::{Certificate, Client, ClientBuilder, redirect};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest silence while waiting for headers or between body chunks.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REDIRECTS: usize = 20;

fn roots() -> Result<Vec<Certificate>, reqwest::Error> {
    let mut roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|der| Certificate::from_der(der))
        .collect::<Result<Vec<_>, _>>()?;
    // Node warns and goes on when the extra file cannot be used.
    if let Some(path) = std::env::var_os("NODE_EXTRA_CA_CERTS")
        && let Ok(pem) = std::fs::read(path)
        && let Ok(extra) = Certificate::from_pem_bundle(&pem)
    {
        roots.extend(extra);
    }
    Ok(roots)
}

fn base() -> Result<ClientBuilder, reqwest::Error> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("*"));
    headers.insert("sec-fetch-mode", HeaderValue::from_static("cors"));
    Ok(Client::builder()
        .user_agent("node")
        .default_headers(headers)
        .http1_only()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(IDLE_TIMEOUT)
        .tls_certs_only(roots()?))
}

/// The client of remote servers and authorization servers.
pub fn remote_client() -> Result<Client, reqwest::Error> {
    let builder = base()?.redirect(redirect::Policy::limited(MAX_REDIRECTS));
    let proxied = std::env::var_os("NODE_USE_ENV_PROXY").is_some_and(|value| value == "1");
    if proxied {
        builder.build()
    } else {
        builder.no_proxy().build()
    }
}

/// The client of the local core: never proxied and, as `node:http`, never redirected.
pub fn loopback_client() -> Result<Client, reqwest::Error> {
    base()?
        .redirect(redirect::Policy::none())
        .no_proxy()
        .build()
}
