//! Where `updater.ts` asks and downloads from: the releases of the fixed repository or, in tests, a
//! server on loopback. Every redirect is followed by hand and checked.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::time::Duration;

use reqwest::{Response, Url, header, redirect};
use sha2::{Digest as _, Sha256};
use tokio::time::{Instant, timeout_at};

use super::contract::{is_hex64, is_semver};
use super::text::Message;
use crate::{Log, http};

pub const DEFAULT_REPO: &str = "aguara-guazu/agent-hub";
pub const DEFAULT_API_BASE: &str = "https://api.github.com";
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(8);
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
pub const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// A real installer is over 80 MB; a smaller one is a broken download or a page.
pub const MIN_ASSET_BYTES: u64 = 20 * 1024 * 1024;
const MANIFEST_MAX_BYTES: usize = 256 * 1024;
const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = "agent-hub-updater";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feed {
    pub api_base: String,
    pub repo: String,
    pub loopback: bool,
}

/// Only literals: `localhost` is resolved by DNS and does not prove the destination is this machine.
pub fn is_loopback_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
    })
}

/// An override of the API or of the repository that does not point at loopback is ignored.
pub fn resolve_feed(api_base: Option<&str>, repo: Option<&str>, log: &Log) -> Feed {
    let api_base = api_base.filter(|value| !value.is_empty());
    let repo = repo.filter(|value| !value.is_empty());
    if let Some(base) = api_base.filter(|base| is_loopback_url(base)) {
        return Feed {
            api_base: base.trim_end_matches('/').to_owned(),
            repo: repo.unwrap_or(DEFAULT_REPO).to_owned(),
            loopback: true,
        };
    }
    if let Some(base) = api_base {
        let host = Url::parse("http://invalid")
            .and_then(|fallback| fallback.join(base))
            .map_or_else(
                |_| base.to_owned(),
                |url| url.host_str().unwrap_or("").to_owned(),
            );
        log(&format!(
            "[updater] se ignora AGENTHUB_UPDATE_API: sólo se admite loopback ({host})"
        ));
    }
    if repo.is_some_and(|repo| repo != DEFAULT_REPO) {
        log(
            "[updater] se ignora AGENTHUB_UPDATE_REPO: sólo se admite junto con un servidor en loopback",
        );
    }
    Feed {
        api_base: DEFAULT_API_BASE.to_owned(),
        repo: DEFAULT_REPO.to_owned(),
        loopback: false,
    }
}

fn same_origin(url: &Url, base: &str) -> bool {
    Url::parse(base).is_ok_and(|base| url.origin() == base.origin())
}

/// Downloads only from `github.com` or `*.githubusercontent.com` over https; in tests, the origin
/// of the loopback feed.
pub fn is_trusted_download(url: &Url, feed: &Feed) -> bool {
    if feed.loopback {
        return same_origin(url, &feed.api_base);
    }
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host == "github.com" || host.ends_with(".githubusercontent.com"))
}

/// A client that follows no redirect by itself and leaves the bytes as they come.
fn client(decode: bool) -> Result<reqwest::Client, Message> {
    let mut builder = hub_mcp::network::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .user_agent(USER_AGENT);
    if !decode {
        builder = builder.no_gzip().no_brotli().no_deflate();
    }
    builder
        .build()
        .map_err(|error| Message::Other(error.to_string()))
}

/// Follows the redirects checking every hop against the allowed origins.
async fn fetch_trusted(
    client: &reqwest::Client,
    url: &str,
    headers: &[(header::HeaderName, String)],
    allow: &(dyn Fn(&Url) -> bool + Sync),
) -> Result<Response, Message> {
    let mut current = Url::parse(url).map_err(|_| Message::Other("Invalid URL".to_owned()))?;
    for _ in 0..=MAX_REDIRECTS {
        if !allow(&current) {
            let host = current.host_str().unwrap_or("").to_owned();
            return Err(Message::UntrustedUrl(host));
        }
        let request = headers
            .iter()
            .fold(client.get(current.clone()), |request, (name, value)| {
                request.header(name, value)
            });
        let response = request
            .send()
            .await
            .map_err(|error| Message::Other(http::failure(&error)))?;
        let status = response.status();
        if !(300..400).contains(&status.as_u16()) {
            return Ok(response);
        }
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|location| location.to_str().ok())
            .filter(|location| !location.is_empty())
            .ok_or(Message::DownloadHttp(status.as_u16()))?;
        current = current
            .join(location)
            .map_err(|_| Message::Other("Invalid URL".to_owned()))?;
    }
    Err(Message::TooManyRedirects)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: Option<f64>,
    pub digest: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub page: String,
    pub assets: Vec<ReleaseAsset>,
}

/// A text of the release, when it is not empty.
fn filled(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)?
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn release(body: &serde_json::Value, repo: &str) -> Result<Release, Message> {
    let version = filled(body, "tag_name")
        .map(|tag| tag.strip_prefix('v').unwrap_or(&tag).to_owned())
        .filter(|version| is_semver(version))
        .ok_or(Message::GithubInvalid)?;
    let assets = body.get("assets").and_then(serde_json::Value::as_array);
    let assets = assets.into_iter().flatten().filter_map(|asset| {
        Some(ReleaseAsset {
            name: filled(asset, "name")?,
            url: filled(asset, "browser_download_url")?,
            size: asset
                .get("size")
                .and_then(serde_json::Value::as_f64)
                .filter(|size| *size != 0.0),
            digest: filled(asset, "digest"),
        })
    });
    Ok(Release {
        notes: body
            .get("body")
            .and_then(serde_json::Value::as_str)
            .map_or_else(String::new, |notes| notes.trim().to_owned()),
        page: body
            .get("html_url")
            .and_then(serde_json::Value::as_str)
            .map_or_else(
                || format!("https://github.com/{repo}/releases/latest"),
                str::to_owned,
            ),
        assets: assets.collect(),
        version,
    })
}

/// The latest release, or `None` when the repository has none.
pub async fn fetch_latest_release(feed: &Feed) -> Result<Option<Release>, Message> {
    let api_base = feed.api_base.trim_end_matches('/');
    let loopback = is_loopback_url(api_base);
    // The query ends at the API of GitHub or, in tests, at the origin of the loopback server.
    let allow = |url: &Url| {
        same_origin(url, api_base)
            || (!loopback && url.scheme() == "https" && url.host_str() == Some("api.github.com"))
    };
    let url = format!("{api_base}/repos/{}/releases/latest", feed.repo);
    let headers = [(header::ACCEPT, "application/vnd.github+json".to_owned())];
    let asked = async {
        let response = fetch_trusted(&client(true)?, &url, &headers, &allow).await?;
        let status = response.status().as_u16();
        if status == 404 {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(Message::GithubHttp(status));
        }
        let body = response
            .bytes()
            .await
            .ok()
            .and_then(|body| serde_json::from_slice(&body).ok())
            .filter(|body: &serde_json::Value| !body.is_null())
            .ok_or(Message::GithubUnreachable)?;
        release(&body, &feed.repo).map(Some)
    };
    match tokio::time::timeout(CHECK_TIMEOUT, asked).await {
        Ok(Err(known @ (Message::GithubHttp(_) | Message::GithubInvalid))) => Err(known),
        Ok(Ok(found)) => Ok(found),
        Ok(Err(_)) | Err(_) => Err(Message::GithubUnreachable),
    }
}

/// The manifest or its signature.
pub(super) async fn fetch_small(
    url: &str,
    allow: &(dyn Fn(&Url) -> bool + Sync),
) -> Result<Vec<u8>, Message> {
    let asked = async {
        let mut response = fetch_trusted(&client(true)?, url, &[], allow).await?;
        if !response.status().is_success() {
            return Err(Message::DownloadHttp(response.status().as_u16()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Message::Other("terminated".to_owned()))?
        {
            body.extend_from_slice(&chunk);
            if body.len() > MANIFEST_MAX_BYTES {
                return Err(Message::ManifestInvalid);
            }
        }
        Ok(body)
    };
    tokio::time::timeout(CHECK_TIMEOUT, asked)
        .await
        .unwrap_or_else(|_| Err(Message::Other(http::TIMED_OUT.to_owned())))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
}

pub struct Download<'a> {
    pub url: &'a str,
    pub target: &'a Path,
    pub expected_bytes: Option<u64>,
    /// `sha256:<hex>`; only with it an interrupted transfer is resumed.
    pub digest: Option<&'a str>,
    pub min_bytes: u64,
    pub timeout: Duration,
    pub idle_timeout: Duration,
    pub allow: &'a (dyn Fn(&Url) -> bool + Sync),
    pub progress: &'a (dyn Fn(Progress) + Sync),
}

/// The value of a digest written as `sha256:<hex>`, in lower case.
pub(super) fn published_digest(digest: &str) -> Option<String> {
    let (scheme, value) = digest.split_at_checked(7)?;
    let value = value.to_ascii_lowercase();
    (scheme.eq_ignore_ascii_case("sha256:") && is_hex64(&value)).then_some(value)
}

/// `bytes <start>-<end>/<total>`.
fn content_range(value: &str) -> Option<(u64, u64)> {
    let digits = |text: &str| {
        (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse::<u64>().ok())
            .flatten()
    };
    let (start, rest) = value.strip_prefix("bytes ")?.split_once('-')?;
    let (end, total) = rest.split_once('/')?;
    digits(end)?;
    Some((digits(start)?, digits(total)?))
}

fn size_of(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |found| found.len())
}

fn hash_file(path: &Path, hash: &mut Sha256) -> io::Result<()> {
    let mut file = fs::File::open(path)?;
    let mut chunk = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        hash.update(&chunk[..read]);
    }
}

/// Why an attempt ended, and whether it was the transfer that failed.
struct Broken {
    message: Message,
    transport: bool,
}

impl<E: Into<Message>> From<E> for Broken {
    fn from(error: E) -> Self {
        Self {
            message: error.into(),
            transport: true,
        }
    }
}

async fn attempt(
    client: &reqwest::Client,
    download: &Download<'_>,
    resume: bool,
    end: Instant,
) -> Result<(), Broken> {
    let expected_hash = download.digest.and_then(published_digest);
    let target = download.target;
    // The clock of the whole download and of the silence between chunks.
    let waiting = |idle_from: Instant| end.min(idle_from + download.idle_timeout);
    let late = || {
        if Instant::now() >= end {
            Message::TimedOut
        } else {
            Message::Stalled
        }
    };
    let mut offset = if resume { size_of(target) } else { 0 };
    let mut hash = Sha256::new();
    if offset > 0 {
        hash_file(target, &mut hash)?;
    }
    let range = (offset > 0).then(|| (header::RANGE, format!("bytes={offset}-")));
    let headers: Vec<_> = range.into_iter().collect();
    let asked = fetch_trusted(client, download.url, &headers, download.allow);
    let mut response = timeout_at(waiting(Instant::now()), asked)
        .await
        .map_err(|_| late())??;
    // These two bring no body.
    let empty = matches!(response.status().as_u16(), 204 | 205);
    if !response.status().is_success() || empty {
        return Err(Message::DownloadHttp(response.status().as_u16()).into());
    }
    let header_of = |name: header::HeaderName| {
        let value = response.headers().get(name)?;
        value.to_str().ok().map(str::to_owned)
    };
    if response.status().as_u16() == 206 {
        let range = header_of(header::CONTENT_RANGE).and_then(|value| content_range(&value));
        let fits = range.is_some_and(|(start, total)| {
            start == offset
                && download
                    .expected_bytes
                    .is_none_or(|expected| expected == total)
        });
        if !fits {
            return Err(Broken {
                message: Message::BadRange,
                transport: false,
            });
        }
    } else {
        // The server ignored the range: start clean.
        offset = 0;
        hash = Sha256::new();
    }
    let length = header_of(header::CONTENT_LENGTH).and_then(|value| value.parse::<u64>().ok());
    let total_bytes = download.expected_bytes.or_else(|| {
        length
            .filter(|length| *length > 0)
            .map(|length| offset + length)
    });
    let mut received_bytes = offset;
    let progress = |received_bytes| {
        (download.progress)(Progress {
            received_bytes,
            total_bytes,
        });
    };
    progress(received_bytes);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(offset > 0)
        .truncate(offset == 0)
        .open(target)?;
    loop {
        let chunk = timeout_at(waiting(Instant::now()), response.chunk())
            .await
            .map_err(|_| late())?
            .map_err(|_| Message::Other("terminated".to_owned()))?;
        let Some(chunk) = chunk else { break };
        hash.update(&chunk);
        received_bytes += chunk.len() as u64;
        progress(received_bytes);
        file.write_all(&chunk)?;
    }
    drop(file);
    let written = size_of(target);
    if total_bytes.is_some_and(|total| total != written) {
        return Err(Message::Incomplete.into());
    }
    let refused = |message| {
        Err(Broken {
            message,
            transport: false,
        })
    };
    if written < download.min_bytes {
        return refused(Message::TooSmall(written));
    }
    if expected_hash.is_some_and(|expected| format!("{:x}", hash.finalize()) != expected) {
        return refused(Message::HashMismatch);
    }
    Ok(())
}

/// Streams to disk. With a pinned SHA-256 an interrupted transfer is resumed, twice at most; what
/// does not end well leaves no file.
pub async fn download_asset(download: Download<'_>) -> Result<(), Message> {
    let client = client(false)?;
    let end = Instant::now() + download.timeout;
    let pinned = download.digest.and_then(published_digest).is_some();
    let mut tries = 0;
    loop {
        let Err(broken) = attempt(&client, &download, tries > 0, end).await else {
            return Ok(());
        };
        let partial = size_of(download.target);
        if broken.transport
            && pinned
            && partial > 0
            && tries < 2
            && Instant::now() < end
            && download
                .expected_bytes
                .is_none_or(|expected| partial < expected)
        {
            tries += 1;
            continue;
        }
        let _ = fs::remove_file(download.target);
        return Err(broken.message);
    }
}
