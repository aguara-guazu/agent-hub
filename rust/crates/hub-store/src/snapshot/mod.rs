//! Local backups in the `.ahb` format of `snapshot.ts`.
//!
//! Layout: magic, manifest length (u32 little endian), JSON manifest and the concatenated
//! compressed entries. The manifest is signed with HMAC-SHA256 over its canonical form.

mod archive;
mod format;

pub use archive::{
    extract_entry, stage_entry, verify, verify_with_keys, write_archive, write_entry,
};
pub use format::{
    Compression, DatabaseEntry, Entry, EntryKind, FORMAT, MAGIC, MAX_ENTRY_BYTES,
    MAX_MANIFEST_BYTES, MAX_TOTAL_BYTES, Manifest, SNAPSHOT_DATABASES, is_authentic, read_header,
    safe_entry_name, sign,
};
