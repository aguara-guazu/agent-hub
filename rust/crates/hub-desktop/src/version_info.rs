//! `version-info.ts`: the version in use and the last one published. It downloads nothing and does
//! not touch the updater.

use std::cmp::Ordering;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::update::feed::Release;
use crate::update::store::compare_versions;
use crate::update::text::Message;
use crate::{BoxFuture, Clock};

const KEEP: i64 = 60 * 60 * 1000;
/// After a failure GitHub is not asked again at each visit: without an account it answers few times.
const KEEP_FAILURE: i64 = 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionInfo {
    pub current: String,
    pub latest: Option<String>,
    pub page: Option<String>,
    /// `unknown`, `outdated` or `up-to-date`.
    pub state: &'static str,
    /// In milliseconds.
    pub checked_at: i64,
}

/// The last release published, if there is any.
pub type Published =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Option<Release>, Message>> + Send + Sync>;

pub struct VersionReader {
    current: String,
    published: Published,
    now: Clock,
    /// Held while GitHub is asked, so that those who come meanwhile get the same answer.
    kept: Mutex<Option<(VersionInfo, i64)>>,
}

impl VersionReader {
    pub fn new(current: String, published: Published, now: Clock) -> Self {
        Self {
            current,
            published,
            now,
            kept: Mutex::new(None),
        }
    }

    pub async fn read(&self) -> VersionInfo {
        let mut kept = self.kept.lock().await;
        if let Some((info, until)) = &*kept
            && *until > (self.now)()
        {
            return info.clone();
        }
        let release = (self.published)().await.ok().flatten();
        // A version that cannot be compared is a failure too.
        let release = release.and_then(|release| {
            let order = compare_versions(&release.version, &self.current)?;
            Some((release, order))
        });
        let checked_at = (self.now)();
        let current = self.current.clone();
        let (info, keep) = match release {
            Some((release, order)) => {
                let state = if order == Ordering::Greater {
                    "outdated"
                } else {
                    "up-to-date"
                };
                let info = VersionInfo {
                    current,
                    latest: Some(release.version),
                    page: Some(release.page),
                    state,
                    checked_at,
                };
                (info, KEEP)
            }
            None => {
                let info = VersionInfo {
                    current,
                    latest: None,
                    page: None,
                    state: "unknown",
                    checked_at,
                };
                (info, KEEP_FAILURE)
            }
        };
        *kept = Some((info.clone(), (self.now)() + keep));
        info
    }
}
