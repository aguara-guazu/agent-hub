//! Local backups in the `.ahb` format of `snapshot.ts`.
//!
//! Layout: magic, manifest length (u32 little endian), JSON manifest and the concatenated
//! compressed entries. The manifest is signed with HMAC-SHA256 over its canonical form.

mod archive;
mod capture;
mod format;
mod journal;
mod prepare;
mod space;
mod store;

pub use archive::{
    extract_entry, stage_entry, verify, verify_with_keys, write_archive, write_entry,
};
pub use capture::Targets;
pub use format::{
    Compression, DatabaseEntry, Entry, EntryKind, FORMAT, MAGIC, MAX_ENTRY_BYTES,
    MAX_MANIFEST_BYTES, MAX_TOTAL_BYTES, Manifest, SNAPSHOT_DATABASES, is_authentic, read_header,
    safe_entry_name, sign,
};
pub use journal::{Journal, journal_file, read_journals, write_journal};
pub use prepare::{PrepareOptions, Prepared};
pub use store::{
    Barrier, CreateOptions, DEFAULT_CAP, Listed, Receipt, Resume, Retention, SnapshotOptions,
    SnapshotStore,
};
