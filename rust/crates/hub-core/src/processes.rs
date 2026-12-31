//! The processes that a previous start of the hub may have left.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hub_gateway::platform;
use hub_js::path::realpath_promises;
use hub_memory::Reply;
use hub_memory::agents::runtime::{Process, Programs};
use hub_memory::error::Error;
use hub_memory::schedules::ports::Processes;
use tokio::process::Command;

use crate::companions::Nearby;

const LISTING_LIMIT: Duration = Duration::from_secs(15);

/// The processes of `listing`, as `lsof -F pn` writes it, that work in `folder` or inside it.
fn working_in(folder: &str, listing: &str) -> Vec<u32> {
    let folder = folder.trim_end_matches('/');
    let mut found = Vec::new();
    let mut process = None;
    for line in listing.lines() {
        if let Some(id) = line.strip_prefix('p') {
            process = id.parse().ok();
        } else if let (Some(at), Some(id)) = (line.strip_prefix('n'), process) {
            let inside = at.strip_prefix(folder);
            let inside = inside.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
            if inside && !found.contains(&id) {
                found.push(id);
            }
        }
    }
    found
}

/// `None` when they cannot be listed, which is not the same as nobody.
async fn holders(folder: &Path) -> Option<Vec<u32>> {
    if cfg!(windows) {
        return None;
    }
    let folder = realpath_promises(folder).ok()?;
    let mut listing = Command::new("lsof");
    listing
        .args(["-nP", "-d", "cwd", "-F", "pn"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let told = tokio::time::timeout(LISTING_LIMIT, listing.output()).await;
    let told = told.ok()?.ok()?;
    // It ends with an error when it could not read some process, with the rest of them listed.
    told.status.code()?;
    let listing = String::from_utf8_lossy(&told.stdout);
    (!listing.is_empty()).then(|| working_in(folder.to_str().unwrap_or_default(), &listing))
}

impl Processes for Nearby {
    fn inspect(&self, id: u32) -> Reply<'_, Process, Error> {
        Box::pin(async move { Ok(self.process(id).await?) })
    }

    fn signal(&self, id: u32, force: bool, group: bool) {
        let signal = match force {
            true => platform::Signal::Kill,
            false => platform::Signal::Terminate,
        };
        // An error is of one that already left.
        let _ = match group {
            true => platform::kill_group(id, signal),
            false => platform::kill_tree(id, signal),
        };
    }

    fn holders<'a>(&'a self, folder: &'a str) -> Reply<'a, Option<Vec<u32>>, Error> {
        Box::pin(async move { Ok(holders(Path::new(folder)).await) })
    }
}
