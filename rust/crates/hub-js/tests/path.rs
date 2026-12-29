//! Both `realpath` variants of Node over a synthetic tree.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use hub_js::path::{realpath_promises, realpath_sync};

#[test]
fn realpath_variants_differ_only_in_letter_case() {
    let temp = std::env::temp_dir().join(format!("hub-js-path-{}", std::process::id()));
    std::fs::create_dir_all(temp.join("Data")).unwrap();
    std::fs::write(temp.join("Data/File.db"), b"").unwrap();
    let _ = std::os::unix::fs::symlink("Data", temp.join("Link"));
    let root = std::fs::canonicalize(&temp).unwrap();
    for real in [realpath_sync, realpath_promises] {
        let through_link = real(&root.join("Link/File.db")).unwrap();
        assert_eq!(through_link, root.join("Data/File.db"));
        assert!(real(&root.join("Data/absent")).is_err());
    }
    // The other spelling only resolves on a volume that ignores case.
    let other = root.join("data/file.db");
    if other.exists() {
        assert_eq!(realpath_sync(&other).unwrap(), other);
        assert_eq!(
            realpath_promises(&other).unwrap(),
            root.join("Data/File.db")
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}
