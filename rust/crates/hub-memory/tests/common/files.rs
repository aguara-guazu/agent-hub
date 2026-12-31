//! Links and permissions, which each system has in its own way.
#![allow(dead_code, clippy::unwrap_used)]

use std::path::Path;

/// 0 on Windows, whose files have no mode.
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
        std::fs::symlink_metadata(path).unwrap();
        0
    }
}

pub fn permit(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(windows)]
    let _ = (path, mode);
}

/// A link to a folder, as the person makes it.
pub fn link(target: impl AsRef<Path>, link: impl AsRef<Path>) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(target, link).unwrap();
}
