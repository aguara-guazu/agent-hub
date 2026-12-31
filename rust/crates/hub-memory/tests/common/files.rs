//! Links and permissions, which each system has in its own way.
#![allow(dead_code, clippy::unwrap_used)]

use std::path::Path;

/// On Windows, what Node says of a file that can be written or not.
pub fn mode(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }
    #[cfg(windows)]
    {
        let written = std::fs::symlink_metadata(path).unwrap().permissions();
        if written.readonly() { 0o444 } else { 0o666 }
    }
}

pub fn permit(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(mode & 0o200 == 0);
        std::fs::set_permissions(path, permissions).unwrap();
    }
}

/// A link to a folder, as the person makes it.
pub fn link(target: impl AsRef<Path>, link: impl AsRef<Path>) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(target, link).unwrap();
}

/// Gives a date to a file or a folder.
pub fn dated(path: &Path, when: std::time::SystemTime) {
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // `FILE_FLAG_BACKUP_SEMANTICS`: without it a folder does not open.
        open.write(true).custom_flags(0x0200_0000);
    }
    open.open(path).unwrap().set_modified(when).unwrap();
}
