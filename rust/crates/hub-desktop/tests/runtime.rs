//! The versioned copy against `gateway-runtime.ts` of 1.0.3, with the tools of macOS over a bundle
//! made for the test, signed ad hoc.

#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used)]

mod common;

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Scratch, reference};
use hub_desktop::command::System;
use hub_desktop::gateway_runtime::{Collect, Ensure, collect, ensure, launcher_script, read_state};
use serde_json::{Value, json};

const NAME: &str = "Agent Hub";

/// `<folder>/<version>/Agent Hub.app`, whose program prints how it was called.
fn bundle(folder: &Path, version: &str) -> PathBuf {
    let app = folder.join(version).join("Agent Hub.app");
    let contents = app.join("Contents");
    fs::create_dir_all(contents.join("MacOS")).unwrap();
    fs::create_dir_all(contents.join("Resources/app/desktop/dist")).unwrap();
    let program = contents.join("MacOS").join(NAME);
    fs::write(&program, "#!/bin/sh\necho \"$ELECTRON_RUN_AS_NODE|$*\"\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        contents.join("Resources/app/desktop/dist/entry.js"),
        "// entry\n",
    )
    .unwrap();
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
         <key>CFBundleExecutable</key><string>{NAME}</string>\
         <key>CFBundleIdentifier</key><string>test.hub.desktop</string>\
         <key>CFBundleShortVersionString</key><string>{version}</string>\
         </dict></plist>\n"
    );
    fs::write(contents.join("Info.plist"), plist).unwrap();
    let signed = Command::new("/usr/bin/codesign")
        .args(["--force", "--deep", "--sign", "-"])
        .arg(&app)
        .output()
        .unwrap();
    assert!(signed.status.success(), "{signed:?}");
    app
}

/// Names that carry a time, a pid or a random part.
fn steady(name: &str) -> String {
    for mark in [".invalid-", ".corrupt-", ".tmp-"] {
        if let Some(at) = name.find(mark) {
            return format!("{}{mark}N", &name[..at]);
        }
    }
    name.to_owned()
}

fn snapshot(root: &Path, folder: &Path, found: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        let name: Vec<String> = path
            .strip_prefix(root)
            .unwrap()
            .iter()
            .map(|part| steady(&part.to_string_lossy()))
            .collect();
        let name = name.join("/");
        let mode = meta.permissions().mode() & 0o777;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).unwrap();
            found.push(format!("{name} -> {}", target.display()));
        } else if meta.is_dir() {
            found.push(format!("{name}/ {mode:o}"));
            snapshot(root, &path, found);
        } else {
            let mut text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
            if name.ends_with(".runtime-owner") {
                let parent = fs::metadata(path.parent().unwrap()).unwrap();
                let mut owner: Value = serde_json::from_str(&text).unwrap();
                // The device and inode differ between the two sides.
                for (key, own) in [("dev", parent.dev()), ("ino", parent.ino())] {
                    let same = owner[key] == json!(own.to_string());
                    owner[key] = json!(if same { "OWN" } else { "OTHER" });
                }
                text = owner.to_string();
            }
            // The signature files of the bundle are copied as they are.
            if name.contains("_CodeSignature") {
                text = "signature".to_owned();
            }
            found.push(format!("{name} {mode:o} {text}"));
        }
    }
    found.sort();
}

/// One state folder for the reference and one for this crate, changed the same way.
struct Sides {
    _scratch: Scratch,
    apps: PathBuf,
    reference: PathBuf,
    ours: PathBuf,
}

impl Sides {
    fn new() -> Self {
        let scratch = Scratch::new();
        let apps = scratch.0.join("apps");
        let reference = scratch.0.join("reference");
        let ours = scratch.0.join("ours");
        fs::create_dir_all(&reference).unwrap();
        fs::create_dir_all(&ours).unwrap();
        Self {
            _scratch: scratch,
            apps,
            reference,
            ours,
        }
    }

    fn both(&self, change: impl Fn(&Path)) {
        change(&self.reference);
        change(&self.ours);
    }

    fn same(&self, step: &str, expected: Value, found: Value) {
        let plain = |value: Value, side: &Path| -> Value {
            let text = value.to_string().replace(side.to_str().unwrap(), "STATE");
            let value: Value = serde_json::from_str(&text).unwrap();
            value
        };
        assert_eq!(
            plain(found, &self.ours),
            plain(expected, &self.reference),
            "{step}"
        );
        let tree = |side: &Path| {
            let mut found = Vec::new();
            snapshot(side, side, &mut found);
            found
        };
        assert_eq!(tree(&self.ours), tree(&self.reference), "tree after {step}");
    }

    /// `executable` is given per side: a copy of the runtime is inside its state folder.
    async fn ensure(
        &self,
        step: &str,
        version: &str,
        executable: impl Fn(&Path) -> PathBuf,
    ) -> Value {
        let expected = reference(
            &json!({ "mode": "runtime", "steps": [{ "op": "ensure", "options": {
            "stateDir": self.reference, "execPath": executable(&self.reference), "version": version,
        } }] }),
        )[0]
        .clone();
        let found = ensure(Ensure {
            state_dir: &self.ours,
            executable: &executable(&self.ours),
            version,
            runner: &System,
            verify_signature: true,
        })
        .await;
        let found = match found {
            Ok(None) => json!({ "ok": null }),
            Ok(Some(done)) => json!({ "ok": {
                "launcher": done.launcher, "versionDir": done.version_folder,
                "appPath": done.app, "cloned": done.cloned,
            } }),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.same(step, expected, found.clone());
        found
    }

    async fn collect(&self, step: &str, startup: bool, keep: &[&str]) -> Value {
        let expected = reference(
            &json!({ "mode": "runtime", "steps": [{ "op": "collect", "options": {
            "stateDir": self.reference, "startup": startup, "keep": keep,
        } }] }),
        )[0]
        .clone();
        let keep: Vec<String> = keep.iter().map(|&kept| kept.to_owned()).collect();
        let found = collect(Collect {
            state_dir: &self.ours,
            startup,
            keep: &keep,
            runner: &System,
        })
        .await;
        let found = match found {
            Ok(removed) => json!({ "ok": removed }),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.same(step, expected, found.clone());
        found
    }

    fn state(&self, step: &str) {
        let expected = reference(&json!({ "mode": "runtime", "steps": [{ "op": "state",
            "options": { "stateDir": self.reference } }] }))[0]
            .clone();
        let found = match read_state(&self.ours) {
            Ok(state) => json!({ "ok": { "current": state.current, "previous": state.previous } }),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.same(step, expected, found);
    }
}

fn program(app: &Path) -> PathBuf {
    app.join("Contents/MacOS").join(NAME)
}

#[tokio::test(flavor = "multi_thread")]
async fn keeps_the_runtime_as_the_reference() {
    let sides = Sides::new();
    let apps: Vec<PathBuf> = ["1.0.0", "2.0.0", "3.0.0", "4.0.0"]
        .map(|version| bundle(&sides.apps, version))
        .to_vec();
    let installed = |at: usize| {
        let app = apps[at].clone();
        move |_: &Path| program(&app)
    };
    sides.state("no state");
    let first = sides.ensure("first", "1.0.0", installed(0)).await;
    assert_eq!(first["ok"]["cloned"], json!(true));
    let again = sides.ensure("again", "1.0.0", installed(0)).await;
    assert_eq!(again["ok"]["cloned"], json!(false));

    // The launcher runs the copy in force.
    let launcher = sides.ours.join("runtime/bin/agenthub-node");
    let ran = Command::new(&launcher).args(["a", "b c"]).output().unwrap();
    let entry = sides
        .ours
        .join("runtime/versions/1.0.0/Agent Hub.app/Contents/Resources/app/desktop/dist/entry.js");
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        format!("1|{} a b c\n", entry.display())
    );

    sides.ensure("second", "2.0.0", installed(1)).await;
    sides.ensure("third", "3.0.0", installed(2)).await;
    sides.state("three versions");

    // A process inside a copy keeps it.
    let mut holders: Vec<_> = [&sides.reference, &sides.ours]
        .map(|side| {
            Command::new("/bin/sleep")
                .arg("30")
                .current_dir(side.join("runtime/versions/1.0.0"))
                .spawn()
                .unwrap()
        })
        .into();
    let kept = sides.collect("in use", false, &[]).await;
    assert_eq!(kept["ok"], json!([]));
    for holder in &mut holders {
        holder.kill().unwrap();
        holder.wait().unwrap();
    }
    let asked = sides.collect("asked to keep", false, &["1.0.0"]).await;
    assert_eq!(asked["ok"], json!([]));

    // A folder that nobody cloned, a marker of another folder and abandoned temporaries.
    sides.both(|side| {
        let versions = side.join("runtime/versions");
        fs::create_dir_all(versions.join("0.1.0")).unwrap();
        fs::create_dir_all(versions.join("0.2.0")).unwrap();
        fs::copy(
            versions.join("1.0.0/.runtime-owner"),
            versions.join("0.2.0/.runtime-owner"),
        )
        .unwrap();
        std::os::unix::fs::symlink(versions.join("1.0.0"), versions.join("0.3.0")).unwrap();
        fs::write(side.join("runtime/state.json.tmp-999999999-ab12"), "x").unwrap();
        fs::write(side.join("runtime/bin/agenthub-node.tmp-1-ab12"), "x").unwrap();
    });
    // The link points inside each side, so its target is compared apart from the tree.
    sides.both(|side| fs::remove_file(side.join("runtime/versions/0.3.0")).unwrap());
    let removed = sides.collect("at the start", true, &[]).await;
    assert_eq!(removed["ok"], json!(["1.0.0"]));
    let temporary = sides.ours.join("runtime/state.json.tmp-999999999-ab12");
    assert!(temporary.exists());
    let removed = sides.collect("collects", false, &[]).await;
    assert_eq!(removed["ok"], json!([]));
    assert!(!temporary.exists());

    sides.ensure("fourth", "4.0.0", installed(3)).await;
    let removed = sides.collect("collects the old", false, &[]).await;
    assert_eq!(removed["ok"], json!(["2.0.0"]));

    // A copy that no longer passes is set aside and cloned again.
    sides.both(|side| {
        let entry =
            "runtime/versions/4.0.0/Agent Hub.app/Contents/Resources/app/desktop/dist/entry.js";
        fs::write(side.join(entry), "// changed\n").unwrap();
    });
    let recloned = sides.ensure("broken copy", "4.0.0", installed(3)).await;
    assert_eq!(recloned["ok"]["cloned"], json!(true));
    sides.collect("recent invalid copy", false, &[]).await;

    // Started from a copy of the runtime.
    let inside = |version: &str| {
        let version = version.to_owned();
        move |side: &Path| {
            program(
                &side
                    .join("runtime/versions")
                    .join(&version)
                    .join("Agent Hub.app"),
            )
        }
    };
    sides
        .ensure("from the runtime", "3.0.0", inside("3.0.0"))
        .await;
    let other = sides
        .ensure("another version from the runtime", "4.0.0", inside("3.0.0"))
        .await;
    assert!(other["error"].is_string());

    let wrong = sides.ensure("wrong version", "9.0.0", installed(3)).await;
    assert!(wrong["error"].is_string());
    let loose = sides
        .ensure("not a bundle", "1.0.0", |_| {
            PathBuf::from("/usr/local/bin/hub")
        })
        .await;
    assert_eq!(loose["ok"], Value::Null);
    sides.ensure("unsafe version", "../1", installed(0)).await;

    for (step, state) in [
        ("broken state", "{"),
        ("state of another shape", "[]"),
        ("state without previous", "{\"current\":null}"),
        (
            "state with a bad version",
            "{\"current\":\"../x\",\"previous\":null}",
        ),
        ("state with a number", "{\"current\":1,\"previous\":null}"),
    ] {
        sides.both(|side| fs::write(side.join("runtime/state.json"), state).unwrap());
        sides.state(step);
        sides.collect(step, false, &[]).await;
    }
    sides
        .ensure("sets the state aside", "4.0.0", installed(3))
        .await;
    let blocked = sides.collect("recent evidence", false, &[]).await;
    assert!(blocked["error"].is_string(), "{blocked}");

    assert_eq!(
        launcher_script("Agent Hub", "it's"),
        reference(&json!({ "mode": "runtime", "steps": [{ "op": "script",
            "options": { "appName": "Agent Hub", "executable": "it's" } }] }))[0]["ok"]
            .as_str()
            .unwrap()
    );
}
