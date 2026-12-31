//! HTTP clients that reach what `fetch` of the 1.0.1 runtime reaches.
//!
//! Measured on Electron 44.3.0: the Mozilla roots plus `NODE_EXTRA_CA_CERTS` (never the system
//! store), the environment proxy only with `NODE_USE_ENV_PROXY=1`, up to 20 redirects, HTTP/1.1,
//! and compressed responses.
//!
//! Redirects are followed here: the headers each hop may carry depend on where it leads.

use std::fmt::Display;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use reqwest::header::{
    ACCEPT_LANGUAGE, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LANGUAGE, CONTENT_LENGTH,
    CONTENT_LOCATION, CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, LOCATION, PROXY_AUTHORIZATION,
};
use reqwest::{Client, ClientBuilder, Method, Response, StatusCode, Url, redirect};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, WebPkiServerVerifier, verify_server_name};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::{self, PemObject};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, OtherError, RootCertStore,
    SignatureScheme,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest silence while waiting for headers or between body chunks.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REDIRECTS: usize = 20;
pub(crate) const SESSION_HEADER: &str = "mcp-session-id";

/// What the person adds with `NODE_EXTRA_CA_CERTS`.
#[derive(Default)]
struct Extra {
    certificates: Vec<CertificateDer<'static>>,
    /// Why the file, or its end, is not used.
    unused: Option<String>,
}

static EXTRA: LazyLock<Extra> = LazyLock::new(|| {
    let path = std::env::var_os("NODE_EXTRA_CA_CERTS").filter(|path| !path.is_empty());
    path.map(|path| Extra::read(Path::new(&path)))
        .unwrap_or_default()
});

impl Extra {
    fn read(path: &Path) -> Self {
        let unused = |why: &dyn Display| Some(format!("{}: {why}", path.display()));
        let pem = match std::fs::read(path) {
            Ok(pem) => pem,
            Err(error) => {
                return Self {
                    unused: unused(&error),
                    ..Self::default()
                };
            }
        };
        let (certificates, failed) = certificates(&pem);
        let known = certificates.iter().cloned();
        let (_, unreadable) = RootCertStore::empty().add_parsable_certificates(known);
        let unused = match failed {
            Some(error) => unused(&error),
            None if certificates.is_empty() => unused(&"no certificates"),
            None if unreadable > 0 => {
                unused(&format!("{unreadable} of its certificates cannot be read"))
            }
            None => None,
        };
        Self {
            certificates,
            unused,
        }
    }
}

/// The ones before the first that is damaged, as Node takes them.
fn certificates(pem: &[u8]) -> (Vec<CertificateDer<'static>>, Option<pem::Error>) {
    // The older label of OpenSSL.
    let pem = String::from_utf8_lossy(pem).replace("X509 CERTIFICATE-----", "CERTIFICATE-----");
    let (mut read, mut failed) = (Vec::new(), None);
    for certificate in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        match certificate {
            Ok(certificate) => read.push(certificate),
            // It would give the same one forever.
            Err(error) => {
                failed = Some(error);
                break;
            }
        }
    }
    (read, failed)
}

/// Why the extra certificates of the person, or some of them, are not used.
pub fn unused_certificates() -> Option<&'static str> {
    EXTRA.unused.as_deref()
}

/// The next element of a DER sequence: its tag, what it holds and what comes after it.
fn element(der: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, der) = der.split_first()?;
    let (&first, der) = der.split_first()?;
    let (length, der) = match first {
        0..=0x7f => (usize::from(first), der),
        0x81 => der.split_first().map(|(&size, der)| (size.into(), der))?,
        0x82 => {
            let (size, der) = der.split_first_chunk::<2>()?;
            (u16::from_be_bytes(*size).into(), der)
        }
        _ => return None,
    };
    let (content, rest) = der.split_at_checked(length)?;
    Some((tag, content, rest))
}

/// The common names of the subject of a certificate.
fn common_names(mut subject: &[u8]) -> Vec<&str> {
    const COMMON_NAME: [u8; 3] = [0x55, 0x04, 0x03];
    let mut names = Vec::new();
    while let Some((_, mut set, rest)) = element(subject) {
        subject = rest;
        while let Some((_, attribute, rest)) = element(set) {
            set = rest;
            if let Some((_, kind, value)) = element(attribute)
                && kind == COMMON_NAME
                && let Some((_, name, _)) = element(value)
            {
                names.extend(std::str::from_utf8(name));
            }
        }
    }
    names
}

/// Whether the common name of a certificate without other names is that of the host, as Node
/// takes it. An address is never one.
fn has_common_name(server: &CertificateDer<'_>, name: &ServerName<'_>) -> bool {
    let ServerName::DnsName(host) = name else {
        return false;
    };
    let host = host.as_ref().trim_end_matches('.');
    let Ok(certificate) = webpki::EndEntityCert::try_from(server) else {
        return false;
    };
    certificate.valid_dns_names().next().is_none()
        && common_names(certificate.subject()).iter().any(|common| {
            let common = common.trim_end_matches('.');
            common.eq_ignore_ascii_case(host)
                || common.strip_prefix("*.").is_some_and(|domain| {
                    let of_host = host.split_once('.').map(|(_, domain)| domain);
                    domain.contains('.')
                        && of_host.is_some_and(|it| it.eq_ignore_ascii_case(domain))
                })
        })
}

/// Also takes a server that presents exactly a certificate that the person added: the ones that
/// `openssl req -x509` makes are of an authority and may only have a common name, and webpki
/// refuses both for a server.
#[derive(Debug)]
struct Verifier {
    usual: Arc<WebPkiServerVerifier>,
    added: Vec<CertificateDer<'static>>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        server: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verified = self
            .usual
            .verify_server_cert(server, intermediates, name, ocsp, now);
        let Err(refusal) = verified else {
            return verified;
        };
        // Its dates were good: webpki looks at them first.
        let may_be_taken = match &refusal {
            rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(cause))) => {
                cause.downcast_ref() == Some(&webpki::Error::CaUsedAsEndEntity)
            }
            rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            ) => true,
            _ => false,
        };
        if !may_be_taken || !self.added.iter().any(|added| added == server) {
            return Err(refusal);
        }
        if !has_common_name(server, name) {
            verify_server_name(&ParsedCertificate::try_from(server)?, name)?;
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.usual
            .verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.usual
            .verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.usual.supported_verify_schemes()
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn verifier(extra: &Extra) -> Result<Verifier, rustls::Error> {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    roots.add_parsable_certificates(extra.certificates.iter().cloned());
    let usual = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider());
    Ok(Verifier {
        usual: usual
            .build()
            .map_err(|error| rustls::Error::General(error.to_string()))?,
        added: extra.certificates.clone(),
    })
}

fn configuration(extra: &Extra) -> Result<ClientConfig, rustls::Error> {
    let mut tls = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier(extra)?))
        .with_no_client_auth();
    // Some CDN edges accept a resumed session and reset the connection right after: AWS Knowledge
    // lost 7 of 160 requests that way, and none with a whole handshake each time.
    tls.resumption = Resumption::disabled();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tls)
}

/// What every client has. The certificates never come from the system, which may have none.
pub fn builder() -> ClientBuilder {
    static TLS: LazyLock<Result<ClientConfig, rustls::Error>> =
        LazyLock::new(|| configuration(&EXTRA));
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
    proxied(builder().redirect(redirect::Policy::none()))
}

/// The client of what is published as a file: its servers send it from another one.
pub fn download_client() -> Result<Client, reqwest::Error> {
    proxied(builder().redirect(redirect::Policy::limited(MAX_REDIRECTS)))
}

fn proxied(builder: ClientBuilder) -> Result<Client, reqwest::Error> {
    let proxied = std::env::var_os("NODE_USE_ENV_PROXY").is_some_and(|value| value == "1");
    if proxied {
        builder.build()
    } else {
        builder.no_proxy().build()
    }
}

/// The client of the local core: never proxied.
pub fn loopback_client() -> Result<Client, reqwest::Error> {
    builder()
        .redirect(redirect::Policy::none())
        .no_proxy()
        .build()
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
