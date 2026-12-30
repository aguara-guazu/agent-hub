//! Local backups in the `.ahb` format of `snapshot.ts`.
//!
//! Layout: magic, manifest length (u32 little endian), JSON manifest and the concatenated
//! compressed entries. The manifest is signed with HMAC-SHA256 over its canonical form.

mod archive;
mod capture;
mod format;
mod journal;
mod plan;
mod prepare;
mod progress;
mod reconcile;
mod recovery;
mod sequences;
mod space;
mod store;
mod upgrade;
mod warnings;

pub use archive::{
    extract_entry, stage_entry, verify, verify_with_keys, write_archive, write_entry,
};
pub use capture::Targets;
pub(crate) use capture::{now, private_directory};
pub(crate) use format::is_snapshot_id;
pub use format::{
    Compression, DatabaseEntry, Entry, EntryKind, FORMAT, MAGIC, MAX_ENTRY_BYTES,
    MAX_MANIFEST_BYTES, MAX_TOTAL_BYTES, Manifest, SNAPSHOT_DATABASES, is_authentic, read_header,
    safe_entry_name, sign,
};
pub use journal::{Journal, JournalError, journal_file, read_journals, write_journal};
pub use prepare::{PrepareOptions, Prepared};
pub use progress::{Progress, SnapshotProgress, Transfer};
pub use recovery::{Recovery, RecoveryAction};
pub(crate) use space::require_backup_space;
pub(crate) use store::put;
pub use store::{
    Barrier, CreateOptions, DEFAULT_CAP, Listed, Receipt, Resume, Retention, SnapshotOptions,
    SnapshotStore,
};
pub(crate) use upgrade::upgrade_field;
pub use upgrade::{
    ProvisionalBackup, Publication, UpgradeOrigin, discard_provisional_backup,
    with_replacement_backup, with_upgrade_backups,
};
