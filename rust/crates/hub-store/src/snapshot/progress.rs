//! Progress of a snapshot operation, one variant for each callback of `SnapshotOptions` in
//! `snapshot.ts`.

use std::cell::Cell;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const COPY_INTERVAL: Duration = Duration::from_millis(500);

/// Direction of the bytes of `SnapshotProgress::Transfer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    Write,
    Verify,
    Extract,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotProgress<'a> {
    /// `onVerifyArchive`: the upgrade starts verifying the archive it wrote.
    VerifyArchive,
    /// `onInspectCopy`: an integrity check of this database copy starts.
    InspectCopy(&'a Path),
    /// `onBackupCopy`: bytes copied by the cut, starting at zero.
    BackupCopy(u64),
    /// `onArchiveProgress`: uncompressed bytes added to the archive.
    ArchiveProgress(u64),
    /// `onSpaceEntry`: one more file or directory examined.
    SpaceEntry,
    /// `onSourceCheck`: bytes of the source file being compared.
    SourceCheck(u64),
    /// `onTransfer`.
    Transfer(Transfer, u64),
}

type Observer = dyn Fn(SnapshotProgress<'_>) + Send + Sync;

/// Where the progress goes. The default discards it.
#[derive(Clone, Default)]
pub struct Progress(Option<Arc<Observer>>);

impl Progress {
    pub fn new(observer: impl Fn(SnapshotProgress<'_>) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(observer)))
    }

    pub(super) fn emit(&self, event: SnapshotProgress<'_>) {
        if let Some(observer) = &self.0 {
            observer(event);
        }
    }
}

impl fmt::Debug for Progress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(if self.0.is_some() {
            "Progress(observed)"
        } else {
            "Progress(none)"
        })
    }
}

/// `BackupCopy` as the worker of 1.0.1 reports it: growing totals, at most one every half second,
/// and the final total.
pub(super) struct CopyMeter<'a> {
    progress: &'a Progress,
    copied: Cell<u64>,
    sent: Cell<u64>,
    last: Cell<Option<Instant>>,
}

impl<'a> CopyMeter<'a> {
    pub fn new(progress: &'a Progress) -> Self {
        progress.emit(SnapshotProgress::BackupCopy(0));
        Self {
            progress,
            copied: Cell::new(0),
            sent: Cell::new(0),
            last: Cell::new(None),
        }
    }

    /// `bytes` of the file in progress; `complete` adds them to the total.
    pub fn add(&self, bytes: u64, complete: bool) {
        let total = self.copied.get() + bytes;
        if complete {
            self.copied.set(total);
        }
        let recent = self
            .last
            .get()
            .is_some_and(|at| at.elapsed() < COPY_INTERVAL);
        if total > self.sent.get() && !recent {
            self.send(total);
        }
    }

    pub fn finish(&self) {
        if self.copied.get() > self.sent.get() {
            self.send(self.copied.get());
        }
    }

    fn send(&self, total: u64) {
        self.progress.emit(SnapshotProgress::BackupCopy(total));
        self.sent.set(total);
        self.last.set(Some(Instant::now()));
    }
}
