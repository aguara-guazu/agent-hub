//! What the verification command of an assistant may move or write in its worktree. 1.0.3 has no
//! such limits, so there is nothing to compare with.
#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used)]

use hub_memory::Cancel;
use hub_memory::assistants::verify::{Tree, verify_worktree};

#[tokio::test]
async fn the_repository_and_the_submodules_stay_where_they_are() {
    let root = std::env::temp_dir().join(format!("hub-verify-tree-{}", uuid::Uuid::new_v4()));
    let (work, home) = (root.join("work"), root.join("home"));
    for folder in [".git", "vendor/deep/lib", "free"] {
        std::fs::create_dir_all(work.join(folder)).unwrap();
    }
    std::fs::create_dir_all(&home).unwrap();
    let work = hub_js::path::realpath_sync(&work).unwrap();
    let submodules = ["vendor/deep/lib".to_owned()];
    let tree = Tree {
        directory: &work,
        submodules: &submodules,
    };
    let cancel = Cancel::never();
    for (argv, allowed) in [
        (["touch", "free/new"].as_slice(), true),
        (&["touch", "vendor/beside"], true),
        (&["touch", ".git/config"], false),
        (&["touch", "vendor/deep/lib/new"], false),
        (&["mv", "vendor/deep/lib", "free/lib"], false),
        (&["mv", "vendor/deep", "free/deep"], false),
        (&["mv", "vendor", "moved"], false),
        (&["mv", "free", "moved"], true),
    ] {
        let argv: Vec<String> = argv.iter().map(|word| (*word).to_owned()).collect();
        let done = verify_worktree(&argv, &tree, &home, &cancel).await;
        assert_eq!(done.is_ok(), allowed, "{argv:?}: {done:?}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}
