//! `agenthub-swap` against `agenthub-swap.c` of 1.0.3, compiled here, over bundles of the test.

#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Scratch, repository};

const ID: &str = "lq3x9-0a1b2c3d";

/// What a case passes and how the folders are before it.
struct Case {
    name: &'static str,
    /// `{root}` stands for the folder of the case.
    args: Vec<String>,
    /// The script that runs the helper, given as `$1`, with the lock in `$2`.
    shell: String,
    prepare: fn(&Path),
}

fn held(root: &Path) -> PathBuf {
    root.join("update/swap-back.lock")
}

fn bundles(root: &Path) {
    let apps = root.join("apps");
    for (name, version) in [("Hub.app", "1"), (&format!("Hub.app.incoming-{ID}"), "2")] {
        fs::create_dir_all(apps.join(name).join("Contents")).unwrap();
        fs::write(apps.join(name).join("Contents/version"), version).unwrap();
    }
    fs::create_dir_all(root.join("update")).unwrap();
    fs::write(held(root), "").unwrap();
    fs::write(root.join("update/other"), "").unwrap();
}

/// Every entry under `root` with what it holds.
fn tree(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let held = if meta.is_dir() {
                folders.push(path.clone());
                String::new()
            } else {
                fs::read_to_string(&path).unwrap_or_default()
            };
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            found.push(format!("{name} {held}"));
        }
    }
    found.sort();
    found
}

fn run(helper: &Path, case: &Case) -> (Option<i32>, String, Vec<String>) {
    let root = Scratch::new();
    bundles(&root.0);
    (case.prepare)(&root.0);
    let folder = root.0.to_str().unwrap();
    let output = Command::new("/bin/sh")
        .arg("-c")
        .arg(&case.shell)
        .arg("sh")
        .arg(helper)
        .arg(held(&root.0))
        .args(case.args.iter().map(|arg| arg.replace("{root}", folder)))
        .env_remove("AGENTHUB_SWAP_LOCK_FD")
        .env_remove("AGENTHUB_SWAP_LOCK_PATH")
        .output()
        .unwrap();
    for entry in ["apps", "update"] {
        let _ = fs::set_permissions(root.0.join(entry), fs::Permissions::from_mode(0o755));
    }
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).replace(folder, "{root}"),
        tree(&root.0),
    )
}

fn cases() -> Vec<Case> {
    let installed = "{root}/apps/Hub.app".to_owned();
    let incoming = format!("{{root}}/apps/Hub.app.incoming-{ID}");
    let pair = vec![installed.clone(), incoming.clone()];
    // The helper replaces the shell, with the lock on descriptor 3.
    let normal = r#"helper=$1 lock=$2; shift 2; exec 3<>"$lock"; AGENTHUB_SWAP_LOCK_FD=3 AGENTHUB_SWAP_LOCK_PATH="$lock" exec "$helper" "$@""#;
    let with = |fd: &str, path: &str| {
        format!(
            r#"helper=$1 lock=$2; shift 2; exec 3<>"$lock"; AGENTHUB_SWAP_LOCK_FD="{fd}" AGENTHUB_SWAP_LOCK_PATH="{path}" exec "$helper" "$@""#
        )
    };
    let case = |name, args: Vec<String>| Case {
        name,
        args,
        shell: normal.to_owned(),
        prepare: |_| {},
    };
    let locked = |name, shell: String| Case {
        name,
        args: pair.clone(),
        shell,
        prepare: |_| {},
    };
    let staged = |name, prepare: fn(&Path)| Case {
        name,
        args: pair.clone(),
        shell: normal.to_owned(),
        prepare,
    };
    let named = |name, left: &str, right: &str| {
        case(
            name,
            vec![format!("{{root}}/{left}"), format!("{{root}}/{right}")],
        )
    };
    vec![
        case("swaps", pair.clone()),
        case("no-arguments", Vec::new()),
        case("one-argument", vec![installed.clone()]),
        case(
            "three-arguments",
            vec![installed.clone(), incoming.clone(), incoming.clone()],
        ),
        locked("no-lock", r#"helper=$1; shift 2; exec "$helper" "$@""#.to_owned()),
        locked("empty-fd", with("", "$lock")),
        locked("spaced-fd", with(" 3", "$lock")),
        locked("signed-fd", with("+3", "$lock")),
        locked("trailing-fd", with("3 ", "$lock")),
        locked("standard-fd", with("2", "$lock")),
        locked("huge-fd", with("99999999999999999999", "$lock")),
        locked("closed-fd", with("9", "$lock")),
        locked("relative-lock", with("3", "swap-back.lock")),
        locked("other-lock", with("3", "${lock%/*}/other")),
        locked("missing-lock", with("3", "$lock-gone")),
        locked(
            "linked-lock",
            r#"helper=$1 lock=$2; shift 2; ln -s "$lock" "$lock-link"; exec 3<>"$lock"; AGENTHUB_SWAP_LOCK_FD=3 AGENTHUB_SWAP_LOCK_PATH="$lock-link" exec "$helper" "$@""#.to_owned(),
        ),
        locked(
            "folder-fd",
            r#"helper=$1 lock=$2; shift 2; exec 3<"${lock%/*}"; AGENTHUB_SWAP_LOCK_FD=3 AGENTHUB_SWAP_LOCK_PATH="${lock%/*}" exec "$helper" "$@""#.to_owned(),
        ),
        // Another open file description holds the lock while the helper runs.
        locked(
            "busy-lock",
            r#"helper=$1 lock=$2; shift 2; exec 3<>"$lock" 4<>"$lock"; /usr/bin/perl -e 'use Fcntl qw(:flock); open(my $held, "+<&=", 4) or die; flock($held, LOCK_EX) or die' ; AGENTHUB_SWAP_LOCK_FD=3 AGENTHUB_SWAP_LOCK_PATH="$lock" exec "$helper" "$@""#.to_owned(),
        ),
        case(
            "relative",
            vec!["apps/Hub.app".to_owned(), incoming.clone()],
        ),
        named("missing", "apps/None.app", &format!("apps/None.app.incoming-{ID}")),
        staged("linked-stage", |root| {
            let stage = root.join(format!("apps/Hub.app.incoming-{ID}"));
            fs::rename(&stage, root.join("apps/real")).unwrap();
            symlink(root.join("apps/real"), stage).unwrap();
        }),
        staged("file-stage", |root| {
            let stage = root.join(format!("apps/Hub.app.incoming-{ID}"));
            fs::remove_dir_all(&stage).unwrap();
            fs::write(stage, "").unwrap();
        }),
        Case {
            prepare: |root| {
                fs::create_dir_all(root.join(format!("else/Hub.app.incoming-{ID}"))).unwrap();
            },
            ..named("other-parent", "apps/Hub.app", &format!("else/Hub.app.incoming-{ID}"))
        },
        named("doubled-slash", "apps//Hub.app/", &format!("apps/Hub.app.incoming-{ID}/")),
        named("reversed", &format!("apps/Hub.app.incoming-{ID}"), "apps/Hub.app"),
        Case {
            prepare: |root| {
                fs::create_dir_all(root.join(format!("apps/Hub.incoming-{ID}"))).unwrap();
                fs::create_dir_all(root.join("apps/Hub")).unwrap();
            },
            ..named("not-an-app", "apps/Hub", &format!("apps/Hub.incoming-{ID}"))
        },
        Case {
            prepare: |root| {
                fs::create_dir_all(root.join("apps/Hub.app.incoming-short")).unwrap();
            },
            ..named("short-id", "apps/Hub.app", "apps/Hub.app.incoming-short")
        },
        Case {
            prepare: |root| {
                let long = "a".repeat(65);
                fs::create_dir_all(root.join(format!("apps/Hub.app.incoming-{long}"))).unwrap();
            },
            ..named(
                "long-id",
                "apps/Hub.app",
                &format!("apps/Hub.app.incoming-{}", "a".repeat(65)),
            )
        },
        Case {
            prepare: |root| {
                fs::create_dir_all(root.join("apps/Hub.app.incoming-lq3x9_0a1b")).unwrap();
            },
            ..named("strange-id", "apps/Hub.app", "apps/Hub.app.incoming-lq3x9_0a1b")
        },
        Case {
            prepare: |root| {
                fs::create_dir_all(root.join(format!("apps/Two.app.incoming-{ID}"))).unwrap();
            },
            ..named("other-app", "apps/Hub.app", &format!("apps/Two.app.incoming-{ID}"))
        },
        staged("read-only-parent", |root| {
            fs::set_permissions(root.join("apps"), fs::Permissions::from_mode(0o555)).unwrap();
        }),
        // It can be written and not opened: the exchange happens and cannot be flushed.
        staged("unreadable-parent", |root| {
            fs::set_permissions(root.join("apps"), fs::Permissions::from_mode(0o333)).unwrap();
        }),
    ]
}

#[test]
fn exchanges_as_the_reference() {
    let built = Scratch::new();
    let original = built.0.join("agenthub-swap-c");
    let compiled = Command::new("/usr/bin/cc")
        .args(["-O2", "-Wall", "-Werror", "-o"])
        .arg(&original)
        .arg(repository().join("desktop/scripts/agenthub-swap.c"))
        .status()
        .unwrap();
    assert!(compiled.success(), "the reference did not compile");
    let ported = Path::new(env!("CARGO_BIN_EXE_agenthub-swap"));
    let mut codes = Vec::new();
    for case in cases() {
        let expected = run(&original, &case);
        let found = run(ported, &case);
        assert_eq!(found, expected, "{}", case.name);
        codes.push((case.name, found.0.unwrap()));
    }
    // The cases reach every way out.
    let ways: Vec<i32> = [0, 1, 2, 64]
        .into_iter()
        .filter(|way| codes.iter().any(|(_, code)| code == way))
        .collect();
    assert_eq!(ways, [0, 1, 2, 64], "{codes:?}");
}
