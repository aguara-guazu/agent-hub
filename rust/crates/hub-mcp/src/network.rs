//! HTTP clients that reach what `fetch` of the 1.0.1 runtime reaches.
//!
//! Measured on Electron 44.3.0: the Mozilla roots plus `NODE_EXTRA_CA_CERTS` (never the system
//! store), the environment proxy only with `NODE_USE_ENV_PROXY=1`, up to 20 redirects, HTTP/1.1,
//! and compressed responses.
//!
//! Redirects are followed here: the headers each hop may carry depend on where it leads.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use reqwest::header::{
    ACCEPT_LANGUAGE, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LANGUAGE, CONTENT_LENGTH,
    CONTENT_LOCATION, CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, LOCATION, PROXY_AUTHORIZATION,
};
use reqwest::{Client, ClientBuilder, Method, Response, StatusCode, Url, redirect};
use rustls::client::Resumption;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest silence while waiting for headers or between body chunks.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REDIRECTS: usize = 20;
pub(crate) const SESSION_HEADER: &str = "mcp-session-id";

fn roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    // Node warns and goes on when the extra file cannot be used.
    if let Some(path) = std::env::var_os("NODE_EXTRA_CA_CERTS")
        && let Ok(pem) = std::fs::read(path)
        && let Ok(extra) = CertificateDer::pem_slice_iter(&pem).collect::<Result<Vec<_>, _>>()
    {
        roots.add_parsable_certificates(extra);
    }
    roots
}

fn configuration() -> Result<ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots())
        .with_no_client_auth();
    // Some CDN edges accept a resumed session and reset the connection right after: AWS Knowledge
    // lost 7 of 160 requests that way, and none with a whole handshake each time.
    tls.resumption = Resumption::disabled();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tls)
}

fn base() -> ClientBuilder {
    static TLS: LazyLock<Result<ClientConfig, rustls::Error>> = LazyLock::new(configuration);
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("*"));
    headers.insert("sec-fetch-mode", HeaderValue::from_static("cors"));
    let builder = Client::builder()
        .user_agent("node")
        .default_headers(headers)
        .http1_only()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(IDLE_TIMEOUT);
    match &*TLS {
        Ok(tls) => builder.tls_backend_preconfigured(tls.clone()),
        // Refused by `build`, that gives the error.
        Err(error) => builder.tls_backend_preconfigured(error.clone()),
    }
}

/// The client of remote servers and authorization servers.
pub fn remote_client() -> Result<Client, reqwest::Error> {
    let builder = base().redirect(redirect::Policy::none());
    let proxied = std::env::var_os("NODE_USE_ENV_PROXY").is_some_and(|value| value == "1");
    if proxied {
        builder.build()
    } else {
        builder.no_proxy().build()
    }
}

/// The client of the local core: never proxied.
pub fn loopback_client() -> Result<Client, reqwest::Error> {
    base().redirect(redirect::Policy::none()).no_proxy().build()
}

/// A request before any redirect.
pub struct Outbound {
    pub method: Method,
    pub url: Url,
    /// Headers of the protocol.
    pub own: HeaderMap,
    /// Headers the person configured. They replace those of `own`.
    pub configured: HeaderMap,
    /// The configured server the `configured` headers belong to; `url` itself when absent.
    pub home: Option<Url>,
    pub body: Option<String>,
}

/// Which redirects a request takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follow {
    /// As the local core expects: the redirect is the reply.
    None,
    Any,
    /// Only within the origin or its default upgrade: the body carries secrets.
    SameServer,
}

pub struct Reply {
    pub response: Response,
    /// Where a redirect led that lost the configured headers, without
    /// credentials, query or fragment.
    pub left_for: Option<String>,
    /// Configured headers were not sent to where the reply came from.
    pub withheld: bool,
}

#[derive(Debug)]
pub enum FetchError {
    Transport(reqwest::Error),
    TooManyRedirects,
    /// A URL that is not HTTP or carries credentials.
    InvalidUrl,
    /// A redirect `Follow::SameServer` refused, with its target without query.
    LeftOrigin(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hop {
    SameOrigin,
    /// Same host from `http` to `https`, both on their default ports.
    Upgrade,
    Foreign,
}

fn hop(from: &Url, to: &Url) -> Hop {
    if from.origin() == to.origin() {
        Hop::SameOrigin
    } else if from.host() == to.host()
        && from.scheme() == "http"
        && to.scheme() == "https"
        && from.port().is_none()
        && to.port().is_none()
    {
        Hop::Upgrade
    } else {
        Hop::Foreign
    }
}

/// The same origin, or its default upgrade to `https`.
pub(crate) fn same_server(from: &Url, to: &Url) -> bool {
    hop(from, to) != Hop::Foreign
}

fn accepted(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
}

fn shown(url: &Url) -> String {
    let mut url = url.clone();
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// One exchange. Followed redirects are taken as `fetch` does, except that a hop to another
/// host, port or to plain HTTP loses the configured headers and the credentials for the rest of
/// the chain. The session stays: behind a redirect it is the destination that issued it.
pub async fn fetch(
    client: &Client,
    outbound: Outbound,
    follow: Follow,
) -> Result<Reply, FetchError> {
    let Outbound {
        mut method,
        mut url,
        mut own,
        mut configured,
        home,
        mut body,
    } = outbound;
    if !accepted(&url) {
        return Err(FetchError::InvalidUrl);
    }
    let mut unauthenticated = false;
    let mut foreign = false;
    let mut withheld = false;
    // The one rule of where configured headers may travel, for first requests and redirects.
    if home.is_some_and(|home| hop(&home, &url) == Hop::Foreign) {
        foreign = true;
        withheld = !configured.is_empty();
        configured.clear();
    }
    let mut redirects = 0;
    loop {
        let mut headers = own.clone();
        for (name, value) in &configured {
            headers.insert(name, value.clone());
        }
        if unauthenticated {
            for name in [AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION] {
                headers.remove(name);
            }
        }
        let mut request = client.request(method.clone(), url.clone()).headers(headers);
        if let Some(body) = &body {
            request = request.body(body.clone());
        }
        let response = request.send().await.map_err(FetchError::Transport)?;
        let status = response.status();
        let target = matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
            .then(|| response.headers().get(LOCATION))
            .flatten()
            .filter(|_| follow != Follow::None);
        let Some(target) = target else {
            return Ok(Reply {
                response,
                left_for: foreign.then(|| shown(&url)),
                withheld,
            });
        };
        let next = std::str::from_utf8(target.as_bytes())
            .ok()
            .and_then(|target| url.join(target).ok())
            .filter(accepted)
            .ok_or(FetchError::InvalidUrl)?;
        if redirects == MAX_REDIRECTS {
            return Err(FetchError::TooManyRedirects);
        }
        redirects += 1;
        let to_get = (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
            && method == Method::POST)
            || (status == StatusCode::SEE_OTHER && method != Method::GET && method != Method::HEAD);
        if to_get {
            method = Method::GET;
            body = None;
            for name in [
                CONTENT_TYPE,
                CONTENT_LENGTH,
                CONTENT_ENCODING,
                CONTENT_LANGUAGE,
                CONTENT_LOCATION,
            ] {
                own.remove(&name);
                configured.remove(&name);
            }
        }
        let hop = hop(&url, &next);
        if follow == Follow::SameServer && hop == Hop::Foreign {
            return Err(FetchError::LeftOrigin(shown(&next)));
        }
        match hop {
            Hop::SameOrigin => {}
            Hop::Upgrade => unauthenticated = true,
            Hop::Foreign => {
                unauthenticated = true;
                foreign = true;
                withheld |= !configured.is_empty();
                configured.clear();
            }
        }
        url = next;
    }
}

#[cfg(test)]
mod tests;
