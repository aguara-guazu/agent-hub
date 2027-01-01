//! The recovery, the drain client, the health confirmation and the probe against those of 1.0.3.
//! Needs `node` and `desktop/dist`. Everything happens on synthetic installations.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod common;
#[path = "common/install.rs"]
mod install;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_contracts::Secret;
use hub_desktop::BoxFuture;
use hub_desktop::command::System;
use hub_desktop::update::contract::{Identity, Phase};
use hub_desktop::update::health::{
    HealthDeps, LegacyRollback, StableHealth, close_legacy_rollback, confirm_when_healthy,
    when_stably_healthy,
};
use hub_desktop::update::hint::Answer;
use hub_desktop::update::journal::{self, Journal};
use hub_desktop::update::lease::{DrainClient, DrainLease, DrainPorts, Request};
use hub_desktop::update::probe::probe_memory_mcp;
use hub_desktop::update::recovery::{RecoveryDeps, recover_transaction};
#[cfg(target_os = "macos")]
use hub_desktop::update::watchdog::{
    executable_of, executable_under, list_processes, no_swap_running, ps_time, same_process,
};
use hub_desktop::update::watchdog::{proven_gone, start_time_of};
use serde_json::{Value, json};
use tokio::time::Instant;

use install::{ID, Install, bundle, steady};

const FROM: &str = "1.0.0";
const TO: &str = "1.1.0";
const WATCHDOG: u32 = 4242;
const NOBODY: u32 = 4_194_305;

fn reference(input: &Value) -> Value {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/recovery-reference.mjs"
    );
    let mut child = Command::new("node")
        .arg(fixture)
        .env("REPOSITORY", common::repository())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.to_string().as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "the reference failed");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[derive(Clone, Copy, Debug)]
struct Case {
    phase: Option<Phase>,
    layout: &'static str,
    running: &'static str,
    watchdog: &'static str,
    state: &'static str,
    extra: &'static str,
}

fn build(case: &Case) -> Install {
    let install = Install::new(FROM, TO);
    let (installed, incoming) = match case.layout {
        "not-swapped" => (FROM, Some(TO)),
        "swapped" => (TO, Some(FROM)),
        "gone-new" => (TO, None),
        "gone-old" => (FROM, None),
        // Replaced by hand, with the download still beside it.
        "replaced" => (TO, Some(TO)),
        "replaced-unreadable" => (TO, Some("")),
        // Given back, with a part of the failed version still beside it.
        "restored-unreadable" => (FROM, Some("")),
        "replaced-file" => (TO, None),
        _ => (FROM, Some(FROM)),
    };
    bundle(&install.installed, installed);
    if let Some(incoming) = incoming {
        bundle(&install.incoming, incoming);
    }
    let update = &install.update_dir;
    match case.state {
        "present" => fs::write(update.join("state.json"), r#"{"blacklist":[]}"#).unwrap(),
        "corrupt" => fs::write(update.join("state.json"), "{").unwrap(),
        _ => {}
    }
    let mut transaction = install.transaction(
        case.phase.unwrap_or(Phase::Staged),
        Identity {
            pid: NOBODY,
            start: "before".to_owned(),
        },
    );
    if case.watchdog != "none" {
        transaction.watchdog = Some(Identity {
            pid: WATCHDOG,
            start: "then".to_owned(),
        });
    }
    match case.extra {
        "bad-runtime" => transaction.paths.runtime_old.push_str(".other"),
        "other-installed" => bundle(&install.root.0.join("apps/Other.app"), FROM),
        _ => {}
    }
    if case.phase.is_some() {
        install.write(&transaction);
    }
    let file = journal::journal_file(update);
    match case.extra {
        "corrupt-journal" => fs::write(&file, "{").unwrap(),
        "foreign-journal" => fs::write(&file, r#"{"transaction_id":"x"}"#).unwrap(),
        "loose" => {
            for name in [
                "started-abc.json",
                "healthy-abc.json",
                "watchdog-ready-abc.json",
                "rollback-request-abc.json",
                "rollback-ready-abc.json",
                "watchdog-abc",
                "started-.json",
                "other-abc.json",
                "watchdog-a_c",
            ] {
                fs::write(update.join(name), "{}").unwrap();
            }
        }
        "marker" | "marker-other" => {
            let version = if case.extra == "marker" { TO } else { FROM };
            let marker =
                json!({ "transaction_id": ID, "version": version, "at": "2026-01-01T00:00:00Z" });
            fs::write(journal::healthy_file(update, ID), marker.to_string()).unwrap();
        }
        "locked" => set_mode(update, 0o500),
        _ => {}
    }
    install
}

fn set_mode(folder: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(folder, fs::Permissions::from_mode(mode)).unwrap();
}

fn cases() -> Vec<Case> {
    let phases = [
        Phase::Staged,
        Phase::WatchdogReady,
        Phase::SwapIntent,
        Phase::Swapped,
        Phase::Launched,
        Phase::Admitting,
        Phase::Admitted,
        Phase::Healthy,
        Phase::Done,
        Phase::RolledBack,
        Phase::Ambiguous,
    ];
    let mut cases = Vec::new();
    let base = |phase| Case {
        phase: Some(phase),
        layout: "not-swapped",
        running: FROM,
        watchdog: "none",
        state: "present",
        extra: "",
    };
    for phase in phases {
        for layout in ["not-swapped", "swapped", "gone-new", "gone-old", "unknown"] {
            for running in [FROM, TO] {
                for watchdog in ["none", "alive", "dead"] {
                    cases.push(Case {
                        layout,
                        running,
                        watchdog,
                        ..base(phase)
                    });
                }
            }
        }
    }
    for state in ["absent", "corrupt"] {
        cases.push(Case {
            state,
            ..base(Phase::RolledBack)
        });
        cases.push(Case {
            state,
            watchdog: "alive",
            ..base(Phase::Launched)
        });
    }
    for extra in ["marker", "marker-other"] {
        cases.push(Case {
            layout: "gone-new",
            running: TO,
            extra,
            ..base(Phase::Healthy)
        });
    }
    // A removal that was cut.
    for (phase, layout, running, watchdog, extra) in [
        (Phase::RolledBack, "restored-unreadable", FROM, "dead", ""),
        (Phase::RolledBack, "restored-unreadable", FROM, "alive", ""),
        (Phase::SwapIntent, "restored-unreadable", FROM, "dead", ""),
        (Phase::Ambiguous, "restored-unreadable", FROM, "dead", ""),
        (Phase::Healthy, "replaced-unreadable", TO, "none", "marker"),
        (Phase::Healthy, "replaced-unreadable", TO, "none", ""),
        (Phase::Done, "replaced-unreadable", TO, "none", ""),
    ] {
        cases.push(Case {
            layout,
            running,
            watchdog,
            extra,
            ..base(phase)
        });
    }
    for extra in ["remove-nothing", "remove-throws"] {
        cases.push(Case {
            extra,
            ..base(Phase::Staged)
        });
        cases.push(Case {
            extra,
            ..base(Phase::RolledBack)
        });
        cases.push(Case {
            extra,
            layout: "swapped",
            running: TO,
            ..base(Phase::Healthy)
        });
        cases.push(Case {
            extra,
            layout: "swapped",
            running: TO,
            ..base(Phase::Done)
        });
    }
    cases.push(Case {
        layout: "gone-new",
        running: TO,
        extra: "locked",
        ..base(Phase::Done)
    });
    for extra in [
        "bad-runtime",
        "other-installed",
        "corrupt-journal",
        "foreign-journal",
    ] {
        cases.push(Case {
            extra,
            ..base(Phase::Staged)
        });
    }
    for (layout, extra) in [
        ("not-swapped", "loose"),
        ("gone-old", "loose"),
        ("gone-old", ""),
    ] {
        cases.push(Case {
            phase: None,
            layout,
            extra,
            ..base(Phase::Staged)
        });
    }
    cases
}

/// What the system says of a failed write is worded differently by each runtime.
fn without_system_errors(mut found: Value) -> Value {
    for line in found["logs"].as_array_mut().unwrap() {
        let text = line.as_str().unwrap();
        if let Some(at) = text.find("no se pudo cerrar la transacción") {
            let end = text[at..].find(": ").map_or(text.len(), |end| at + end);
            *line = json!(text[..end]);
        }
    }
    found
}

/// The cases where the port closes a transaction that 1.0.3 keeps.
fn replaced_outside(case: &Case) -> bool {
    let unverified = match case.phase {
        Some(Phase::Staged) => matches!(case.watchdog, "none" | "dead"),
        Some(Phase::WatchdogReady) => case.watchdog == "dead",
        _ => false,
    };
    unverified
        && case.running == TO
        && matches!(case.layout, "swapped" | "gone-new")
        && case.extra.is_empty()
}

/// The stuck transactions that the port discards and 1.0.3 keeps.
fn abandoned_exchange(case: &Case) -> bool {
    matches!(case.phase, Some(Phase::SwapIntent | Phase::Ambiguous))
        && matches!(
            case.layout,
            "not-swapped" | "gone-old" | "restored-unreadable"
        )
        && case.running == FROM
        && case.watchdog == "dead"
        && case.extra.is_empty()
}

/// The removal of what was not to stay that was cut before the journal was closed: 1.0.3 looks for
/// both versions, and keeps the transaction for good. Gives how the port closes it.
fn half_removed(case: &Case) -> Option<&'static str> {
    match case.phase? {
        Phase::RolledBack
            if case.running == FROM
                && matches!(case.layout, "gone-old" | "restored-unreadable") =>
        {
            Some(if case.watchdog == "alive" {
                "rolled_back_pending_watchdog"
            } else {
                "rolled_back_cleaned"
            })
        }
        Phase::Healthy if case.layout == "replaced-unreadable" && case.extra == "marker" => {
            Some("cleaned")
        }
        Phase::Done if case.layout == "replaced-unreadable" => Some("cleaned"),
        _ => None,
    }
}

/// The same, found by a version installed by hand with no download left beside it.
fn replaced_while_stuck(case: &Case) -> bool {
    matches!(case.phase, Some(Phase::SwapIntent | Phase::Ambiguous))
        && case.layout == "gone-new"
        && case.running == TO
        && case.watchdog == "dead"
        && case.extra.is_empty()
}

/// The exchange that was made and that 1.0.3 leaves without who takes it back: it does not look at
/// the watchdog in `swap_intent`, and never leaves `ambiguous`.
fn exchanged_unwatched(case: &Case) -> bool {
    let unwatched = match case.phase {
        Some(Phase::SwapIntent) => case.watchdog != "alive",
        Some(Phase::Ambiguous) => case.watchdog == "dead",
        _ => false,
    };
    unwatched && case.layout == "swapped" && case.running == TO && case.extra.is_empty()
}

/// A transaction left in `swap_intent` or `ambiguous`, and each condition that is missing to
/// discard it.
#[cfg(target_os = "macos")]
#[test]
fn discards_an_exchange_that_never_happened() {
    #[derive(Clone, Copy)]
    struct Stuck {
        case: Case,
        swapping: bool,
        opened: &'static str,
    }
    let base = Stuck {
        case: Case {
            phase: Some(Phase::Ambiguous),
            layout: "not-swapped",
            running: FROM,
            watchdog: "dead",
            state: "present",
            extra: "",
        },
        swapping: false,
        opened: "",
    };
    let with = |change: fn(&mut Stuck)| {
        let mut stuck = base;
        change(&mut stuck);
        stuck
    };
    let cases = [
        ("every condition", base, None),
        (
            "every condition in swap_intent",
            with(|stuck| stuck.case.phase = Some(Phase::SwapIntent)),
            None,
        ),
        (
            "the old version wrote its start marker",
            with(|stuck| stuck.opened = "old-marker"),
            None,
        ),
        (
            "a living watchdog",
            with(|stuck| stuck.case.watchdog = "alive"),
            Some("vigía"),
        ),
        (
            "a watchdog that cannot be inspected",
            with(|stuck| stuck.case.watchdog = "unknown"),
            Some("vigía"),
        ),
        (
            "no record of the watchdog",
            with(|stuck| stuck.case.watchdog = "none"),
            Some("vigía"),
        ),
        (
            "an exchange running",
            with(|stuck| stuck.swapping = true),
            Some("intercambio en curso"),
        ),
        (
            "the bundles exchanged",
            with(|stuck| stuck.case.layout = "swapped"),
            Some("las dos rutas"),
        ),
        (
            "no download beside the bundle",
            with(|stuck| stuck.case.layout = "gone-old"),
            None,
        ),
        (
            "a part of the download beside the bundle",
            with(|stuck| stuck.case.layout = "restored-unreadable"),
            None,
        ),
        (
            "another version beside the bundle",
            with(|stuck| stuck.case.layout = "unknown"),
            Some("las dos rutas"),
        ),
        (
            "another version runs than the installed one",
            with(|stuck| stuck.case.running = TO),
            Some("no es la que corre"),
        ),
        (
            "the new app recorded",
            with(|stuck| {
                stuck.case.phase = Some(Phase::SwapIntent);
                stuck.opened = "record";
            }),
            Some("llegó a abrirse"),
        ),
        (
            "a start marker of the new version",
            with(|stuck| {
                stuck.case.phase = Some(Phase::SwapIntent);
                stuck.opened = "new-marker";
            }),
            Some("llegó a abrirse"),
        ),
        (
            "an unreadable start marker",
            with(|stuck| {
                stuck.case.phase = Some(Phase::SwapIntent);
                stuck.opened = "bad-marker";
            }),
            Some("llegó a abrirse"),
        ),
        (
            "a health marker",
            with(|stuck| {
                stuck.case.phase = Some(Phase::SwapIntent);
                stuck.opened = "healthy";
            }),
            Some("llegó a abrirse"),
        ),
    ];
    for (name, stuck, missing) in cases {
        let case = stuck.case;
        let install = build(&case);
        let update = &install.update_dir;
        let marker = |version: &str| {
            json!({ "transaction_id": ID, "version": version, "pid": NOBODY, "start": "before" })
                .to_string()
        };
        let started = journal::started_file(update, ID);
        match stuck.opened {
            "old-marker" => fs::write(&started, marker(FROM)).unwrap(),
            "new-marker" => fs::write(&started, marker(TO)).unwrap(),
            "bad-marker" => fs::write(&started, "{").unwrap(),
            "healthy" => fs::write(journal::healthy_file(update, ID), "{}").unwrap(),
            "record" => {
                let mut transaction = install.transaction(
                    case.phase.unwrap(),
                    Identity {
                        pid: NOBODY,
                        start: "before".to_owned(),
                    },
                );
                transaction.watchdog = Some(Identity {
                    pid: WATCHDOG,
                    start: "then".to_owned(),
                });
                transaction.new_app = Some(Identity {
                    pid: NOBODY,
                    start: "new".to_owned(),
                });
                install.write(&transaction);
            }
            _ => {}
        }
        let incoming_before = install.incoming.exists();
        let installed = install.installed.to_str().unwrap().to_owned();
        let logs = RefCell::new(Vec::new());
        let found = recover_transaction(&RecoveryDeps {
            state_dir: &install.state_dir,
            update_dir: update,
            installed: &installed,
            version: case.running,
            remove_tree: &journal::remove,
            pid: std::process::id(),
            alive: &|_| case.watchdog == "alive",
            gone: &|_| case.watchdog == "dead",
            no_swap: &|| !stuck.swapping,
            patience: Duration::ZERO,
            exchange: Duration::ZERO,
            log: &|line| logs.borrow_mut().push(line.to_owned()),
        })
        .unwrap();
        assert!(install.installed.exists(), "{name}");
        let journal = journal::journal_file(update).exists();
        match missing {
            None => {
                assert_eq!(found.name(), "cleaned", "{name}");
                assert!(!journal && !install.incoming.exists(), "{name}");
            }
            Some(reason) => {
                assert_ne!(found.name(), "cleaned", "{name}");
                assert!(journal, "{name}");
                assert_eq!(install.incoming.exists(), incoming_before, "{name}");
                let logs = logs.borrow();
                assert!(
                    logs.iter().any(|line| line.contains(reason)),
                    "{name}: {logs:?}"
                );
            }
        }
    }
}

/// A transaction left in `ambiguous` whose bundles tell how it ended, and each condition that is
/// missing to go on from there.
#[cfg(target_os = "macos")]
#[test]
fn resolves_what_was_left_without_an_outcome() {
    #[derive(Clone, Copy)]
    struct Left {
        layout: &'static str,
        running: &'static str,
        watchdog: &'static str,
        swapping: bool,
        opened: bool,
    }
    let exchanged = Left {
        layout: "swapped",
        running: TO,
        watchdog: "dead",
        swapping: false,
        opened: true,
    };
    let undone = Left {
        layout: "not-swapped",
        running: FROM,
        ..exchanged
    };
    let mut cases = vec![
        (
            "the exchange was made",
            exchanged,
            "monitor_without_watchdog",
        ),
        (
            "and the new version never opened",
            Left {
                opened: false,
                ..exchanged
            },
            "monitor_without_watchdog",
        ),
        ("it was made and undone", undone, "rolled_back_cleaned"),
        (
            "the old version runs from the exchanged bundle",
            Left {
                running: FROM,
                ..exchanged
            },
            "ambiguous",
        ),
        (
            "the backup is gone",
            Left {
                layout: "gone-new",
                watchdog: "alive",
                ..exchanged
            },
            "ambiguous",
        ),
    ];
    for base in [exchanged, undone] {
        for watchdog in ["alive", "unknown", "none"] {
            cases.push((watchdog, Left { watchdog, ..base }, "ambiguous"));
        }
        cases.push((
            "an exchange running",
            Left {
                swapping: true,
                ..base
            },
            "ambiguous",
        ));
    }
    for (name, left, expected) in cases {
        let install = build(&Case {
            phase: Some(Phase::Ambiguous),
            layout: left.layout,
            running: left.running,
            watchdog: left.watchdog,
            state: "present",
            extra: "",
        });
        let update = &install.update_dir;
        let mut transaction = journal::read_transaction(update).found().unwrap();
        transaction.new_app = left.opened.then(nobody);
        install.write(&transaction);
        let asked = [
            journal::rollback_request_file(update, ID),
            journal::rollback_ready_file(update, ID),
        ];
        for file in &asked {
            fs::write(file, "{}").unwrap();
        }
        let installed = install.installed.to_str().unwrap().to_owned();
        let beside = install.incoming.exists();
        let found = recover_transaction(&RecoveryDeps {
            state_dir: &install.state_dir,
            update_dir: update,
            installed: &installed,
            version: left.running,
            remove_tree: &journal::remove,
            pid: std::process::id(),
            alive: &|_| left.watchdog == "alive",
            gone: &|_| left.watchdog == "dead",
            no_swap: &|| !left.swapping,
            patience: Duration::ZERO,
            exchange: Duration::ZERO,
            log: &|_| {},
        })
        .unwrap();
        assert_eq!(found.name(), expected, "{name}");
        assert!(install.installed.exists(), "{name}");
        let after = journal::read_transaction(update).found();
        match expected {
            "monitor_without_watchdog" => {
                let after = after.unwrap();
                assert_eq!(after.phase, Phase::Swapped, "{name}");
                assert_eq!(after.new_app, None, "{name}");
                assert!(asked.iter().all(|file| !file.exists()), "{name}");
                assert!(install.incoming.exists(), "{name}");
            }
            "rolled_back_cleaned" => {
                assert!(after.is_none() && !install.incoming.exists(), "{name}");
                let state = fs::read_to_string(update.join("state.json")).unwrap();
                assert!(state.contains(TO), "{name}: {state}");
            }
            _ => {
                assert_eq!(after.unwrap().phase, Phase::Ambiguous, "{name}");
                assert_eq!(install.incoming.exists(), beside, "{name}");
                assert!(asked.iter().all(|file| file.exists()), "{name}");
            }
        }
    }
}

/// The bundles change sides while the watchdog or the exchange are being ruled out.
#[cfg(target_os = "macos")]
#[test]
fn looks_at_the_bundles_once_nothing_can_move_them() {
    let cases = [
        ("swap_intent", Phase::SwapIntent, "not-swapped", FROM),
        ("ambiguous", Phase::Ambiguous, "not-swapped", FROM),
        ("an exchange undone", Phase::Ambiguous, "swapped", TO),
    ];
    for during_gone in [false, true] {
        for (name, phase, layout, running) in cases {
            let install = build(&Case {
                phase: Some(phase),
                layout,
                running,
                watchdog: "dead",
                state: "present",
                extra: "",
            });
            let update = &install.update_dir;
            let installed = install.installed.to_str().unwrap().to_owned();
            let versions = || {
                [&install.installed, &install.incoming].map(|path| journal::bundle_version(path))
            };
            let [before_installed, before_incoming] = versions();
            let moved = std::cell::Cell::new(false);
            let exchange = || {
                if !moved.replace(true) {
                    let aside = install.root.0.join("apps/aside");
                    fs::rename(&install.installed, &aside).unwrap();
                    fs::rename(&install.incoming, &install.installed).unwrap();
                    fs::rename(&aside, &install.incoming).unwrap();
                }
            };
            let found = recover_transaction(&RecoveryDeps {
                state_dir: &install.state_dir,
                update_dir: update,
                installed: &installed,
                version: running,
                remove_tree: &journal::remove,
                pid: std::process::id(),
                alive: &|_| false,
                gone: &|_| {
                    if during_gone {
                        exchange();
                    }
                    true
                },
                no_swap: &|| {
                    if !during_gone {
                        exchange();
                    }
                    true
                },
                patience: Duration::ZERO,
                exchange: Duration::ZERO,
                log: &|_| {},
            })
            .unwrap();
            let name = format!("{name}, gone {during_gone}");
            assert!(moved.get(), "{name}");
            assert_eq!(found.name(), "ambiguous", "{name}");
            assert_eq!(versions(), [before_incoming, before_installed], "{name}");
            let after = journal::read_transaction(update).found().unwrap();
            assert_eq!(after.phase, phase, "{name}");
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn reopens_only_its_own_unresolved_transaction() {
    for (phase, id, reopens) in [
        (Phase::Ambiguous, ID, true),
        (Phase::Ambiguous, "another-transaction", false),
        (Phase::Admitted, ID, false),
    ] {
        let install = build(&Case {
            phase: Some(phase),
            layout: "swapped",
            running: TO,
            watchdog: "dead",
            state: "present",
            extra: "",
        });
        let update = &install.update_dir;
        let asked = journal::rollback_request_file(update, id);
        fs::write(&asked, "{}").unwrap();
        let before = install.snapshot();
        assert_eq!(journal::reopen_exchanged(update, id).is_ok(), reopens);
        assert_eq!(
            install.snapshot() == before,
            !reopens,
            "{} {id}",
            phase.name()
        );
        assert_eq!(asked.exists(), !reopens, "{} {id}", phase.name());
    }
}

/// The old version opened again before the exchange cancels the watchdog, and discards the
/// download as soon as it ends.
#[cfg(target_os = "macos")]
#[test]
fn waits_for_the_watchdog_that_it_cancels() {
    for (patience, expected) in [(5_000, "cleaned"), (0, "ambiguous")] {
        let install = build(&Case {
            phase: Some(Phase::SwapIntent),
            layout: "not-swapped",
            running: FROM,
            watchdog: "alive",
            state: "present",
            extra: "",
        });
        let update = &install.update_dir;
        let installed = install.installed.to_str().unwrap().to_owned();
        let looks = std::cell::Cell::new(0);
        let found = recover_transaction(&RecoveryDeps {
            state_dir: &install.state_dir,
            update_dir: update,
            installed: &installed,
            version: FROM,
            remove_tree: &journal::remove,
            pid: std::process::id(),
            alive: &|_| true,
            gone: &|_| {
                let phase = journal::read_transaction(update).found().unwrap().phase;
                assert_eq!(phase, Phase::Ambiguous);
                looks.set(looks.get() + 1);
                looks.get() > 3
            },
            no_swap: &|| true,
            patience: Duration::from_millis(patience),
            exchange: Duration::ZERO,
            log: &|_| {},
        })
        .unwrap();
        assert_eq!(found.name(), expected);
        let kept = expected == "ambiguous";
        assert_eq!(journal::journal_file(update).exists(), kept);
        assert_eq!(install.incoming.exists(), kept);
        assert!(install.installed.exists());
    }
}

/// The old version opened again while the watchdog exchanges the bundles: it waits for the outcome,
/// and does not cancel what is being done.
#[cfg(target_os = "macos")]
#[test]
fn does_not_cancel_an_exchange_in_course() {
    for (outcome, expected, phase) in [
        ("exchanged", "waiting_watchdog", Some(Phase::Swapped)),
        ("refused", "cleaned", None),
        ("endless", "ambiguous", Some(Phase::SwapIntent)),
    ] {
        let install = build(&Case {
            phase: Some(Phase::SwapIntent),
            layout: "not-swapped",
            running: FROM,
            watchdog: "alive",
            state: "present",
            extra: "",
        });
        let update = &install.update_dir;
        let installed = install.installed.to_str().unwrap().to_owned();
        let owner = journal::read_transaction(update).found().unwrap().old_app;
        let lock = journal::acquire_swap_lock(update, &owner).unwrap().unwrap();
        let (one, other) = (&install.installed, &install.incoming);
        let logs = std::cell::RefCell::new(Vec::new());
        let looks = std::cell::Cell::new(0);
        let found = std::thread::scope(|scope| {
            let _exchange = scope.spawn(move || {
                let lock = lock;
                std::thread::sleep(Duration::from_millis(600));
                if outcome == "exchanged" {
                    let aside = one.with_extension("aside");
                    fs::rename(one, &aside).unwrap();
                    fs::rename(other, one).unwrap();
                    fs::rename(&aside, other).unwrap();
                    journal::advance_phase(update, ID, Phase::Swapped, journal::Patch::default())
                        .unwrap();
                } else if outcome == "refused" {
                    journal::advance_phase(update, ID, Phase::Ambiguous, journal::Patch::default())
                        .unwrap();
                } else {
                    std::thread::sleep(Duration::from_secs(1));
                }
                drop(lock);
            });
            recover_transaction(&RecoveryDeps {
                state_dir: &install.state_dir,
                update_dir: update,
                installed: &installed,
                version: FROM,
                remove_tree: &journal::remove,
                pid: std::process::id(),
                alive: &|_| true,
                gone: &|_| {
                    looks.set(looks.get() + 1);
                    outcome == "refused" && looks.get() > 2
                },
                no_swap: &|| true,
                patience: Duration::from_secs(5),
                exchange: Duration::from_millis(if outcome == "endless" { 200 } else { 20_000 }),
                log: &|line| logs.borrow_mut().push(line.to_owned()),
            })
            .unwrap()
        });
        assert_eq!(found.name(), expected, "{:?}", logs.borrow());
        let after = journal::read_transaction(update).found();
        assert_eq!(after.map(|after| after.phase), phase, "{outcome}");
        assert!(install.installed.exists());
        assert_eq!(install.incoming.exists(), phase.is_some(), "{outcome}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn sees_an_exchange_that_is_running() {
    let scratch = common::Scratch::new();
    let program = scratch.0.join("agenthub-swap");
    fs::copy("/bin/sleep", &program).unwrap();
    let signed = Command::new("/usr/bin/codesign")
        .args(["-s", "-", "-f"])
        .arg(&program)
        .output()
        .unwrap();
    assert!(signed.status.success(), "{signed:?}");
    let mut child = Command::new(&program).arg("30").spawn().unwrap();
    let seen = no_swap_running();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!seen);
}

/// A transaction left in `swap_intent` or `ambiguous` and found by a version installed by hand,
/// and each condition that is missing to discard it.
#[cfg(target_os = "macos")]
#[test]
fn discards_the_download_that_an_installation_by_hand_left() {
    let base = Case {
        phase: Some(Phase::Ambiguous),
        layout: "replaced",
        running: TO,
        watchdog: "dead",
        state: "present",
        extra: "",
    };
    let cases = [
        ("every condition", base, false, None),
        (
            "every condition in swap_intent",
            Case {
                phase: Some(Phase::SwapIntent),
                ..base
            },
            false,
            None,
        ),
        (
            "an unreadable version beside the bundle",
            Case {
                layout: "replaced-unreadable",
                ..base
            },
            false,
            Some("no se puede leer"),
        ),
        (
            "nothing beside the bundle",
            Case {
                layout: "gone-new",
                ..base
            },
            false,
            None,
        ),
        (
            "a file that is no bundle beside it",
            Case {
                layout: "replaced-file",
                ..base
            },
            false,
            Some("no se puede leer"),
        ),
        (
            "another version installed than the one that runs",
            Case {
                running: "1.2.0",
                ..base
            },
            false,
            Some("no es la que corre"),
        ),
        (
            "a living watchdog",
            Case {
                watchdog: "alive",
                ..base
            },
            false,
            Some("vigía"),
        ),
        (
            "a watchdog that cannot be inspected",
            Case {
                watchdog: "unknown",
                ..base
            },
            false,
            Some("vigía"),
        ),
        (
            "no record of the watchdog",
            Case {
                watchdog: "none",
                ..base
            },
            false,
            Some("vigía"),
        ),
        (
            "an exchange running",
            base,
            true,
            Some("intercambio en curso"),
        ),
    ];
    for (name, case, swapping, missing) in cases {
        let install = build(&case);
        if case.layout == "replaced-file" {
            fs::write(&install.incoming, "not a bundle").unwrap();
        }
        let update = &install.update_dir;
        let installed = install.installed.to_str().unwrap().to_owned();
        let before = (install.installed.exists(), install.incoming.exists());
        let logs = RefCell::new(Vec::new());
        let found = recover_transaction(&RecoveryDeps {
            state_dir: &install.state_dir,
            update_dir: update,
            installed: &installed,
            version: case.running,
            remove_tree: &journal::remove,
            pid: std::process::id(),
            alive: &|_| case.watchdog == "alive",
            gone: &|_| case.watchdog == "dead",
            no_swap: &|| !swapping,
            patience: Duration::ZERO,
            exchange: Duration::ZERO,
            log: &|line| logs.borrow_mut().push(line.to_owned()),
        })
        .unwrap();
        assert!(install.installed.exists(), "{name}");
        let journal = journal::journal_file(update).exists();
        match missing {
            None => {
                assert_eq!(found.name(), "cleaned", "{name}");
                assert!(!journal && !install.incoming.exists(), "{name}");
            }
            Some(reason) => {
                assert_eq!(found.name(), "ambiguous", "{name}");
                assert!(journal, "{name}");
                assert_eq!(
                    (install.installed.exists(), install.incoming.exists()),
                    before,
                    "{name}"
                );
                let logs = logs.borrow();
                assert!(
                    logs.iter().any(|line| line.contains(reason)),
                    "{name}: {logs:?}"
                );
            }
        }
    }
}

/// The recovery of a version installed by hand over a prepared update, and each condition that is
/// missing for it.
#[cfg(target_os = "macos")]
#[test]
fn closes_what_an_installation_by_hand_left_behind() {
    let base = Case {
        phase: Some(Phase::WatchdogReady),
        layout: "swapped",
        running: TO,
        watchdog: "dead",
        state: "present",
        extra: "",
    };
    let staged = Case {
        phase: Some(Phase::Staged),
        watchdog: "none",
        ..base
    };
    let cases = [
        ("every condition", base, "cleaned"),
        ("staged, before any watchdog", staged, "cleaned"),
        (
            "another phase",
            Case {
                phase: Some(Phase::SwapIntent),
                ..base
            },
            "monitor_without_watchdog",
        ),
        (
            "a living watchdog",
            Case {
                watchdog: "alive",
                ..base
            },
            "ambiguous",
        ),
        (
            "a watchdog that cannot be inspected",
            Case {
                watchdog: "unknown",
                ..base
            },
            "ambiguous",
        ),
        (
            "no record of the watchdog it needs",
            Case {
                watchdog: "none",
                ..base
            },
            "ambiguous",
        ),
        (
            "run by the version that staged it",
            Case {
                running: FROM,
                ..base
            },
            "ambiguous",
        ),
        (
            "another bundle installed than the one that runs",
            Case {
                running: "1.2.0",
                ..base
            },
            "ambiguous",
        ),
    ];
    for (name, case, expected) in cases {
        let install = build(&case);
        let installed = install.installed.to_str().unwrap().to_owned();
        let found = recover_transaction(&RecoveryDeps {
            state_dir: &install.state_dir,
            update_dir: &install.update_dir,
            installed: &installed,
            version: case.running,
            remove_tree: &|path| fs::remove_dir_all(path),
            pid: std::process::id(),
            alive: &|_| case.watchdog == "alive",
            gone: &|_| case.watchdog == "dead",
            no_swap: &|| true,
            patience: Duration::ZERO,
            exchange: Duration::ZERO,
            log: &|_| {},
        })
        .unwrap();
        assert_eq!(found.name(), expected, "{name}");
        let kept = expected != "cleaned";
        assert_eq!(
            journal::journal_file(&install.update_dir).exists(),
            kept,
            "{name}"
        );
        assert_eq!(install.incoming.exists(), kept, "{name}");
        assert!(install.installed.exists(), "{name}");
    }
}

/// The tests run under `es_AR.UTF-8`, where `ps` writes the dates in Spanish. The bundle sits
/// under a path that `ps` escapes without a UTF-8 language.
#[cfg(target_os = "macos")]
#[test]
fn finds_the_processes_of_a_bundle_in_any_language() {
    let scratch = common::Scratch::new();
    let folder = scratch.0.join("Aplicación ñ/Hub.app/Contents/MacOS");
    fs::create_dir_all(&folder).unwrap();
    let program = folder.join("Hub");
    fs::copy("/bin/sleep", &program).unwrap();
    let signed = Command::new("/usr/bin/codesign")
        .args(["-s", "-", "-f"])
        .arg(&program)
        .output()
        .unwrap();
    assert!(signed.status.success(), "{signed:?}");
    let mut child = Command::new(&program).arg("30").spawn().unwrap();
    let pid = child.id();
    let spoken = start_time_of(pid).unwrap();
    let listed = list_processes()
        .unwrap()
        .into_iter()
        .find(|process| process.pid == pid);
    let bundle = scratch.0.join("Aplicación ñ/Hub.app");
    let executable = executable_of(pid);
    let both = listed.as_ref().map(|process| {
        [spoken.clone(), process.start.clone()].map(|start| {
            let identity = Identity { pid, start };
            (same_process(&identity), proven_gone(&identity))
        })
    });
    child.kill().unwrap();
    child.wait().unwrap();

    assert_eq!(ps_time(&spoken), None, "{spoken}");
    let listed = listed.expect("the process of the bundle is not listed");
    assert!(ps_time(&listed.start).is_some(), "{}", listed.start);
    assert!(
        executable_under(Some(&listed.executable), &bundle),
        "{listed:?}"
    );
    assert!(
        executable_under(executable.as_deref(), &bundle),
        "{executable:?}"
    );
    assert_eq!(both, Some([(true, false); 2]));
}

#[test]
fn only_an_answer_of_ps_proves_a_process_gone() {
    let living = sleeper("5");
    assert!(!proven_gone(&living));
    let reused = |start: &str| Identity {
        start: start.to_owned(),
        pid: living.pid,
    };
    // A start recorded in another language than English cannot tell a reused pid apart.
    assert!(proven_gone(&reused("Thu Jan 1 00:00:00 2026")));
    assert!(!proven_gone(&reused("jue. 1 ene. 00:00:00 2026")));
    assert!(proven_gone(&nobody()));
}

#[test]
fn recovers_as_the_reference() {
    let cases = cases();
    let pid = std::process::id();
    let installed_of = |install: &Install, case: &Case| {
        let path = if case.extra == "other-installed" {
            install.root.0.join("apps/Other.app")
        } else {
            install.installed.clone()
        };
        path.to_str().unwrap().to_owned()
    };

    let theirs: Vec<Install> = cases.iter().map(build).collect();
    let scenarios: Vec<Value> = cases
        .iter()
        .zip(&theirs)
        .map(|(case, install)| {
            json!({
                "stateDir": install.state_dir,
                "updateDir": install.update_dir,
                "installed": installed_of(install, case),
                "version": case.running,
                "pid": pid,
                "alive": if case.watchdog == "alive" { vec![WATCHDOG] } else { vec![] },
                "remove": case.extra.strip_prefix("remove-"),
            })
        })
        .collect();
    let expected = reference(&json!({ "mode": "recover", "scenarios": scenarios }));

    let mut results = std::collections::BTreeSet::new();
    for (index, case) in cases.iter().enumerate() {
        let install = build(case);
        let logs = RefCell::new(Vec::new());
        let log = |line: &str| logs.borrow_mut().push(line.to_owned());
        let remove = |path: &std::path::Path| match case.extra {
            "remove-nothing" => Ok(()),
            "remove-throws" => Err(std::io::Error::other("EPERM")),
            _ => fs::remove_dir_all(path).or_else(|error| {
                (error.kind() == std::io::ErrorKind::NotFound)
                    .then_some(())
                    .ok_or(error)
            }),
        };
        let installed = installed_of(&install, case);
        let found = recover_transaction(&RecoveryDeps {
            state_dir: &install.state_dir,
            update_dir: &install.update_dir,
            installed: &installed,
            version: case.running,
            remove_tree: &remove,
            pid,
            alive: &|identity| case.watchdog == "alive" && identity.pid == WATCHDOG,
            gone: &|identity| case.watchdog == "dead" && identity.pid == WATCHDOG,
            no_swap: &|| true,
            patience: Duration::ZERO,
            exchange: Duration::ZERO,
            log: &log,
        });
        let root = install.root.0.to_str().unwrap();
        // Why a stuck transaction is kept is a line that 1.0.3 does not write.
        let logs: Vec<String> = logs
            .borrow()
            .iter()
            .filter(|line| !line.contains("no se descarta la transacción"))
            .map(|line| steady(line, root))
            .collect();
        let ours = match found {
            Ok(found) => {
                results.insert(found.name());
                json!({ "result": found.name(), "logs": logs })
            }
            Err(error) => json!({ "error": steady(&error, root), "logs": logs }),
        };
        if cfg!(target_os = "macos")
            && (replaced_outside(case) || abandoned_exchange(case) || replaced_while_stuck(case))
        {
            assert_eq!(ours["result"], "cleaned", "{case:?}");
            assert_eq!(expected[index]["result"], "ambiguous", "{case:?}");
            assert!(!install.incoming.exists(), "{case:?}");
            assert!(
                !journal::journal_file(&install.update_dir).exists(),
                "{case:?}"
            );
            assert!(install.installed.exists(), "{case:?}");
            continue;
        }
        if let Some(outcome) = half_removed(case).filter(|_| cfg!(target_os = "macos")) {
            assert_eq!(ours["result"], outcome, "{case:?}");
            assert_eq!(expected[index]["result"], "ambiguous", "{case:?}");
            assert!(!install.incoming.exists(), "{case:?}");
            // The watchdog that is still there closes it.
            assert_eq!(
                journal::journal_file(&install.update_dir).exists(),
                case.watchdog == "alive",
                "{case:?}"
            );
            assert!(install.installed.exists(), "{case:?}");
            continue;
        }
        if cfg!(target_os = "macos") && exchanged_unwatched(case) {
            assert_eq!(ours["result"], "monitor_without_watchdog", "{case:?}");
            let theirs = &expected[index]["result"];
            assert!(theirs == "monitor" || theirs == "ambiguous", "{case:?}");
            let phase = journal::read_transaction(&install.update_dir)
                .found()
                .map(|found| found.phase);
            assert_eq!(phase, Some(Phase::Swapped), "{case:?}");
            assert!(install.incoming.exists(), "{case:?}");
            continue;
        }
        let other = theirs[index].root.0.to_str().unwrap();
        let reference: Value =
            serde_json::from_str(&steady(&expected[index].to_string(), other)).unwrap();
        assert_eq!(
            without_system_errors(ours),
            without_system_errors(reference),
            "{case:?}"
        );
        assert_eq!(install.snapshot(), theirs[index].snapshot(), "{case:?}");
        set_mode(&install.update_dir, 0o700);
        set_mode(&theirs[index].update_dir, 0o700);
    }
    // The version of a bundle is asked to `/usr/bin/plutil`, which only macOS has, and `main.ts`
    // recovers a transaction only in an app that runs from a `.app`. Elsewhere no layout is known,
    // so `cleaned`, `cleanup_pending`, `monitor`, `monitor_without_watchdog`,
    // `rolled_back_cleaned` and `rolled_back_pending_watchdog` cannot happen.
    if cfg!(target_os = "macos") {
        assert_eq!(
            results.len(),
            9,
            "not every result was reached: {results:?}"
        );
    } else {
        assert_eq!(
            Vec::from_iter(results),
            ["ambiguous", "none", "waiting_watchdog"]
        );
    }
}

struct Scripted {
    answers: Mutex<VecDeque<(u16, String)>>,
    starts: Vec<Option<String>>,
    asked: Mutex<usize>,
    pid: Option<u32>,
    running: bool,
    events: Arc<Mutex<Vec<Value>>>,
}

impl DrainPorts for Scripted {
    fn call(&self, request: Request) -> BoxFuture<'_, Result<Answer, String>> {
        let headers: Vec<Value> = request
            .headers
            .iter()
            .map(|(name, value)| json!([name, value]))
            .collect();
        self.events.lock().unwrap().push(json!([
            "call",
            request.method,
            request.path,
            headers,
            request.body,
        ]));
        let answer = self.answers.lock().unwrap().pop_front();
        Box::pin(async move {
            match answer {
                Some((status, body)) if status != 0 => Ok(Answer { status, body }),
                _ => Err("fetch failed".to_owned()),
            }
        })
    }

    fn core(&self) -> (Option<u32>, bool) {
        (self.pid, self.running)
    }

    fn start_time(&self, _pid: u32) -> BoxFuture<'_, Option<String>> {
        let mut asked = self.asked.lock().unwrap();
        let found = self.starts[(*asked).min(self.starts.len() - 1)].clone();
        *asked += 1;
        Box::pin(async move { found })
    }
}

fn lease_scenarios() -> Vec<Value> {
    let answer = |status: u16, body: Value| {
        let body = match body {
            Value::String(text) => text,
            Value::Null => String::new(),
            other => other.to_string(),
        };
        json!({ "status": status, "body": body })
    };
    let ok = |body: Value| answer(200, body);
    let down = || json!({ "status": 0, "body": "" });
    let grant = |expires: Value| {
        ok(json!({ "lease": "L1", "generation": 3, "expires_in_ms": expires, "boot_id": "B" }))
    };
    let spec = |steps: Value, answers: Vec<Value>| json!({ "steps": steps, "answers": answers, "starts": ["S", "S", null], "pid": 7, "running": true });
    let mut scenarios = vec![spec(
        json!(["acquire", "confirm", "commit"]),
        vec![
            grant(json!(120_000)),
            ok(json!({ "remaining_ms": 119_000 })),
            ok(json!({ "remaining_ms": 118_000 })),
            ok(json!({})),
        ],
    )];
    for refusal in [
        answer(
            409,
            json!({ "reasons": [
                { "code": "busy_jobs", "count": 2 }, { "code": "Bad Code" }, { "code": "x".repeat(41) },
                { "code": "sessions", "count": 1.5 }, { "code": 7 }, { "code": "x".repeat(40), "count": -1 },
            ] }),
        ),
        answer(409, json!({ "reasons": [] })),
        answer(409, json!({ "reasons": "busy" })),
        answer(409, json!({ "reasons": [null, { "code": "busy" }] })),
        answer(503, json!("<html>")),
        down(),
    ] {
        scenarios.push(spec(json!(["acquire"]), vec![refusal]));
    }
    for invalid in [
        grant(json!(60_000)),
        grant(json!(60_001)),
        grant(json!(600_000)),
        grant(json!(600_001)),
        grant(json!(90_000.5)),
        grant(json!("90000")),
        ok(json!({ "lease": "L1", "generation": -1, "expires_in_ms": 120_000, "boot_id": "B" })),
        ok(json!({ "lease": "L1", "generation": 1.5, "expires_in_ms": 120_000, "boot_id": "B" })),
        ok(json!({ "lease": "L1", "generation": 0, "expires_in_ms": 120_000 })),
        ok(json!({ "lease": "L1", "generation": 0, "expires_in_ms": 120_000, "boot_id": "" })),
        ok(json!({ "lease": "", "generation": 0, "expires_in_ms": 120_000, "boot_id": "B" })),
        ok(json!({ "lease": 4, "generation": 0, "expires_in_ms": 120_000, "boot_id": "B" })),
        ok(json!("nothing")),
    ] {
        scenarios.push(spec(
            json!(["acquire"]),
            vec![invalid, ok(json!({ "reopened": true }))],
        ));
    }
    scenarios.push(spec(
        json!(["acquire", "held", "wait 39999", "held", "wait 1", "held"]),
        vec![grant(json!(100_000))],
    ));
    for confirmation in [
        answer(409, json!({})),
        answer(403, json!({})),
        answer(500, json!({})),
        down(),
        ok(json!({})),
        ok(json!({ "remaining_ms": 60_000 })),
        ok(json!({ "remaining_ms": 60_001 })),
        ok(json!({ "remaining_ms": "90000" })),
    ] {
        scenarios.push(spec(
            json!(["acquire", "wait 1000", "confirm"]),
            vec![grant(json!(120_000)), confirmation],
        ));
    }
    for cancellation in [
        ok(json!({ "reopened": false })),
        ok(json!({ "reopened": true })),
        answer(409, json!({})),
        answer(403, json!({})),
        answer(500, json!({})),
        down(),
    ] {
        scenarios.push(spec(
            json!(["acquire", "cancel"]),
            vec![grant(json!(120_000)), cancellation.clone()],
        ));
        scenarios.push(spec(json!(["pending"]), vec![cancellation]));
    }
    let status = |draining: Value, admitted: &str, startup: &str| {
        ok(json!({ "boot_id": "B", "draining": draining,
            "admitted_transaction": admitted, "startup_transaction": startup }))
    };
    let admitted = || ok(json!({ "admitted": true }));
    for (first, second) in [
        (status(json!(true), ID, ""), admitted()),
        (status(json!(false), "", ID), admitted()),
        (status(json!(true), "a", "b"), admitted()),
        (status(json!("yes"), ID, ID), admitted()),
        (ok(json!({ "draining": true })), admitted()),
        (
            answer(500, json!({ "boot_id": "B", "draining": true })),
            admitted(),
        ),
        (down(), admitted()),
        (
            status(json!(true), ID, ID),
            ok(json!({ "admitted": "true" })),
        ),
        (
            status(json!(true), ID, ID),
            answer(409, json!({ "admitted": true })),
        ),
        (status(json!(true), ID, ID), down()),
    ] {
        scenarios.push(spec(json!(["admit"]), vec![first, second]));
    }
    let committing = |change: Value, answers: Vec<Value>| {
        let mut scenario = spec(json!(["acquire", "commit"]), answers);
        for (key, value) in change.as_object().unwrap() {
            scenario[key] = value.clone();
        }
        scenario
    };
    let fine = || {
        vec![
            grant(json!(120_000)),
            ok(json!({ "remaining_ms": 119_000 })),
            ok(json!({})),
        ]
    };
    scenarios.push(committing(json!({ "pid": null }), fine()));
    scenarios.push(committing(json!({ "running": false }), fine()));
    scenarios.push(committing(json!({ "starts": [null] }), fine()));
    scenarios.push(committing(json!({ "starts": ["S"] }), fine()));
    scenarios.push(committing(
        json!({ "starts": ["S", "S", "S", "T"] }),
        fine(),
    ));
    scenarios.push(committing(
        json!({}),
        vec![grant(json!(120_000)), answer(409, json!({}))],
    ));
    scenarios.push(committing(
        json!({}),
        vec![
            grant(json!(120_000)),
            ok(json!({ "remaining_ms": 119_000 })),
            answer(409, json!({})),
        ],
    ));
    scenarios
}

/// The bodies are compared as values: the order of their keys does not reach the core.
fn parsed_bodies(events: &mut Value) {
    for event in events.as_array_mut().unwrap() {
        if event[0] == "call"
            && let Some(body) = event[4].as_str()
        {
            event[4] = serde_json::from_str(body).unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn drains_as_the_reference() {
    let scenarios = lease_scenarios();
    let expected = reference(&json!({ "mode": "lease", "scenarios": scenarios }));
    for (index, spec) in scenarios.iter().enumerate() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let ports = Scripted {
            answers: Mutex::new(
                spec["answers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|answer| {
                        let status = u16::try_from(answer["status"].as_u64().unwrap()).unwrap();
                        (status, answer["body"].as_str().unwrap().to_owned())
                    })
                    .collect(),
            ),
            starts: spec["starts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|start| start.as_str().map(str::to_owned))
                .collect(),
            asked: Mutex::new(0),
            pid: spec["pid"].as_u64().map(|pid| u32::try_from(pid).unwrap()),
            running: spec["running"].as_bool().unwrap(),
            events: events.clone(),
        };
        let logged = events.clone();
        let client = DrainClient::new(
            Arc::new(ports),
            Secret::new("secret-of-the-test".to_owned()),
            Arc::new(move |line: &str| logged.lock().unwrap().push(json!(["log", line]))),
        );
        let origin = Instant::now();
        let millis = |at: Instant| u64::try_from((at - origin).as_millis()).unwrap();
        let mut held: Option<DrainLease> = None;
        let mut results = Vec::new();
        for step in spec["steps"].as_array().unwrap() {
            let step = step.as_str().unwrap();
            results.push(match step {
                "acquire" => match client.acquire().await {
                    Ok(lease) => {
                        let found = json!({ "lease": lease.lease, "generation": lease.generation,
                            "bootId": lease.boot_id, "deadline": millis(lease.deadline) });
                        held = Some(lease);
                        found
                    }
                    Err(reasons) => json!({ "reasons": reasons }),
                },
                "confirm" | "commit" => {
                    let lease = held.as_mut().unwrap();
                    let found = if step == "confirm" {
                        client.confirm(lease, "intercambiar").await.map(|()| Value::Null)
                    } else {
                        client
                            .commit(lease)
                            .await
                            .map(|(pid, start)| json!({ "pid": pid, "start": start }))
                    };
                    match found {
                        Ok(found) => json!({ "ok": found, "deadline": millis(lease.deadline) }),
                        Err(error) => {
                            json!({ "error": error.to_string(), "deadline": millis(lease.deadline) })
                        }
                    }
                }
                "cancel" => {
                    let lease = held.as_ref().unwrap();
                    client.cancel(&lease.lease, lease.generation).await;
                    Value::Null
                }
                "pending" => {
                    client.cancel_pending().await;
                    Value::Null
                }
                "admit" => json!(client.admit_startup(ID).await),
                "held" => json!(client.held(held.as_ref().unwrap())),
                wait => {
                    let millis = wait.strip_prefix("wait ").unwrap().parse().unwrap();
                    tokio::time::advance(Duration::from_millis(millis)).await;
                    Value::Null
                }
            });
        }
        let mut ours = Value::Array(events.lock().unwrap().clone());
        let mut theirs = expected[index]["events"].clone();
        parsed_bodies(&mut ours);
        parsed_bodies(&mut theirs);
        assert_eq!(ours, theirs, "{index} {spec}");
        assert_eq!(
            Value::Array(results),
            expected[index]["results"],
            "{index} {spec}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn waits_for_a_stable_health_as_the_reference() {
    let yes = |count: usize| vec!["yes"; count];
    let after = |mut first: Vec<&'static str>| {
        first.push("yes");
        first
    };
    let run = |answers: Vec<&str>, actions: Value, until: u64| json!({ "answers": answers, "actions": actions, "until": until });
    let runs = vec![
        run(yes(1), json!([]), 60_000),
        run(after(vec!["no", "no"]), json!([]), 60_000),
        run(after([yes(10), vec!["no"]].concat()), json!([]), 90_000),
        run(after(vec!["yes", "throws"]), json!([]), 60_000),
        run(after(vec!["slow", "yes", "slow"]), json!([]), 70_000),
        run(vec!["slow"], json!([]), 70_000),
        run(yes(1), json!([[9_000, "stop"]]), 60_000),
        run(vec!["no"], json!([]), 400_000),
        run(after(vec!["no"; 140]), json!([]), 400_000),
        run(after(vec!["no"; 150]), json!([]), 400_000),
    ];
    let expected = reference(&json!({ "mode": "stable", "runs": runs }));
    for (index, spec) in runs.iter().enumerate() {
        let origin = Instant::now();
        let events = Arc::new(Mutex::new(Vec::new()));
        let at = move || u64::try_from(origin.elapsed().as_millis()).unwrap();
        let answers: VecDeque<String> = spec["answers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|answer| answer.as_str().unwrap().to_owned())
            .collect();
        let seen = events.clone();
        let answers = Mutex::new(answers);
        let health = StableHealth::new(move || {
            let mut answers = answers.lock().unwrap();
            let answer = if answers.len() > 1 {
                answers.pop_front().unwrap()
            } else {
                answers[0].clone()
            };
            seen.lock().unwrap().push(json!([at(), answer]));
            Box::pin(async move {
                if answer == "slow" {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    return true;
                }
                answer == "yes"
            })
        });
        let done = events.clone();
        let watching = when_stably_healthy(health, move || {
            done.lock().unwrap().push(json!([at(), "healthy"]));
            Box::pin(async {})
        });
        let until = |millis: u64| tokio::time::sleep_until(origin + Duration::from_millis(millis));
        for action in spec["actions"].as_array().unwrap() {
            until(action[0].as_u64().unwrap()).await;
            watching.stop();
        }
        until(spec["until"].as_u64().unwrap()).await;
        watching.stop();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(
            Value::Array(events.lock().unwrap().clone()),
            expected[index],
            "{index} {spec}"
        );
    }
}

fn swapped_install(from: &str, to: &str) -> Install {
    let install = Install::new(from, to);
    bundle(&install.installed, to);
    bundle(&install.incoming, from);
    fs::write(install.update_dir.join("state.json"), r#"{"blacklist":[]}"#).unwrap();
    install
}

fn nobody() -> Identity {
    Identity {
        pid: NOBODY,
        start: "before".to_owned(),
    }
}

#[tokio::test(start_paused = true)]
async fn confirms_health_as_the_reference() {
    let cases = [
        (Phase::Swapped, ""),
        (Phase::Launched, ""),
        (Phase::Admitting, ""),
        (Phase::Admitted, ""),
        (Phase::Swapped, "discard"),
        (Phase::Swapped, "confirmed"),
        (Phase::Admitted, "discard"),
        (Phase::Admitted, "confirmed"),
        (Phase::Staged, ""),
        (Phase::SwapIntent, ""),
        (Phase::Healthy, ""),
    ];
    let app = Identity {
        pid: 31,
        start: "now".to_owned(),
    };
    let build = |phase| {
        let install = swapped_install(FROM, TO);
        install.write(&install.transaction(phase, nobody()));
        install
    };
    let theirs: Vec<Install> = cases.iter().map(|(phase, _)| build(*phase)).collect();
    let scenarios: Vec<Value> = cases
        .iter()
        .zip(&theirs)
        .map(|((_, fail), install)| {
            json!({ "updateDir": install.update_dir, "app": { "pid": app.pid, "start": app.start }, "fail": fail })
        })
        .collect();
    let expected = reference(&json!({ "mode": "confirm", "scenarios": scenarios }));

    for (index, (phase, fail)) in cases.into_iter().enumerate() {
        let install = build(phase);
        let events = Arc::new(Mutex::new(Vec::new()));
        let note = |line: &'static str| {
            let events = events.clone();
            move || events.lock().unwrap().push(line.to_owned())
        };
        let (discard, confirmed, completed) =
            (note("discard"), note("confirmed"), note("completed"));
        let logged = events.clone();
        let Journal::Found(transaction) = journal::read_transaction(&install.update_dir) else {
            panic!("no journal");
        };
        let watching = confirm_when_healthy(HealthDeps {
            update_dir: install.update_dir.clone(),
            transaction: *transaction,
            app: app.clone(),
            health: StableHealth::new(|| Box::pin(async { true })),
            discard_backup: Box::new(move || {
                discard();
                Box::pin(async move {
                    if fail == "discard" {
                        return Err(hub_desktop::Error::Update("no se pudo borrar".to_owned()));
                    }
                    Ok(())
                })
            }),
            on_confirmed: Box::new(move || {
                confirmed();
                if fail == "confirmed" {
                    return Err(hub_desktop::Error::Update("sin claves".to_owned()));
                }
                Ok(())
            }),
            on_completed: Box::new(completed),
            log: Arc::new(move |line: &str| logged.lock().unwrap().push(line.to_owned())),
        });
        tokio::time::sleep(Duration::from_secs(120)).await;
        let found = events.lock().unwrap().clone();
        let ours = match watching {
            Ok(watching) => {
                watching.stop();
                json!({ "events": &found })
            }
            Err(error) => json!({ "events": &found, "error": error.to_string() }),
        };
        assert_eq!(ours, expected[index], "{phase:?} {fail}");
        // Only an admitted version gets as far as its backup.
        let reached = found.iter().any(|event| event == "discard");
        assert_eq!(
            reached,
            phase == Phase::Admitted && fail != "confirmed",
            "{phase:?} {fail}"
        );
        assert_eq!(
            install.snapshot(),
            theirs[index].snapshot(),
            "{phase:?} {fail}"
        );
    }
}

/// A process that leaves by itself, reaped as soon as it does.
fn sleeper(seconds: &str) -> Identity {
    let mut child = Command::new("/bin/sleep").arg(seconds).spawn().unwrap();
    let pid = child.id();
    let start = start_time_of(pid).unwrap();
    std::thread::spawn(move || child.wait());
    Identity { pid, start }
}

#[derive(Clone, Copy, Debug)]
struct Legacy {
    from: &'static str,
    phase: Phase,
    change: &'static str,
}

fn legacy_cases() -> Vec<Legacy> {
    let case = |from, phase, change| Legacy {
        from,
        phase,
        change,
    };
    let old = "0.15.6";
    let mut cases = Vec::new();
    for phase in [
        Phase::Staged,
        Phase::WatchdogReady,
        Phase::SwapIntent,
        Phase::Swapped,
        Phase::Launched,
        Phase::Admitting,
        Phase::Admitted,
        Phase::Healthy,
        Phase::Done,
        Phase::RolledBack,
        Phase::Ambiguous,
    ] {
        cases.push(case(old, phase, ""));
    }
    for change in [
        "not-ready",
        "not-swapped",
        "expected",
        "expected-other",
        "no-journal",
        // The version of a bundle can only be read on macOS.
        #[cfg(target_os = "macos")]
        "no-journal-remnants",
        "no-journal-expected",
        "corrupt",
        "request",
        "other-version",
        "other-installed",
        "no-installed",
        "no-watchdog",
        "bad-runtime",
        "confirmed",
    ] {
        cases.push(case(old, Phase::Swapped, change));
    }
    cases.push(case("1.0.0", Phase::Swapped, ""));
    cases.push(case(old, Phase::Launched, "alive-other"));
    cases.push(case(old, Phase::Swapped, "alive-confirmed"));
    cases.push(case(old, Phase::Launched, "own"));
    cases.push(case(old, Phase::Swapped, "watchdog-leaves"));
    cases
}

fn build_legacy(case: Legacy) -> Install {
    let install = swapped_install(case.from, "1.0.0");
    if case.change == "not-swapped" {
        bundle(&install.installed, case.from);
        bundle(&install.incoming, "1.0.0");
    }
    let mut transaction = install.transaction(case.phase, nobody());
    transaction.watchdog = Some(match case.change {
        "alive-other" | "alive-confirmed" | "own" => sleeper("3"),
        "watchdog-leaves" => sleeper("1"),
        _ => nobody(),
    });
    if case.change == "no-watchdog" {
        transaction.watchdog = None;
    }
    if case.change == "bad-runtime" {
        transaction.paths.runtime_old.push_str(".other");
    }
    if !case.change.starts_with("no-journal") {
        install.write(&transaction);
    }
    if case.change == "no-journal" || case.change == "no-journal-expected" {
        fs::remove_dir_all(&install.incoming).unwrap();
    }
    let update = &install.update_dir;
    match case.change {
        "corrupt" => fs::write(journal::journal_file(update), "{").unwrap(),
        "request" => fs::write(journal::rollback_request_file(update, ID), "{}").unwrap(),
        "confirmed" | "alive-confirmed" => {
            let marker =
                json!({ "transaction_id": ID, "version": "1.0.0", "at": "2026-01-01T00:00:00Z" });
            fs::write(journal::healthy_file(update, ID), marker.to_string()).unwrap();
        }
        _ => {}
    }
    install
}

fn legacy_spec(case: Legacy, install: &Install) -> Value {
    let installed = install.installed.to_str().unwrap();
    let installed = match case.change {
        "other-installed" => Some(format!("{installed}.other.app")),
        "no-installed" => None,
        _ => Some(installed.to_owned()),
    };
    json!({
        "updateDir": install.update_dir,
        "stateDir": install.state_dir,
        "installed": installed,
        "version": if case.change == "other-version" { "1.0.1" } else { "1.0.0" },
        "expected": match case.change {
            "expected" | "no-journal-expected" => Some(ID),
            "expected-other" => Some("other"),
            _ => None,
        },
        "ready": case.change != "not-ready",
        "own": case.change == "own",
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn closes_the_rollback_of_0_15_as_the_reference() {
    let mut taken = 0;
    for case in legacy_cases() {
        let theirs = build_legacy(case);
        let spec = legacy_spec(case, &theirs);
        let expected = reference(&json!({ "mode": "legacy", "scenarios": [spec] }));
        let install = build_legacy(case);
        let spec = legacy_spec(case, &install);
        if case.change == "own" {
            let Journal::Found(mut transaction) = journal::read_transaction(&install.update_dir)
            else {
                panic!("no journal");
            };
            let pid = std::process::id();
            transaction.new_app = Some(Identity {
                pid,
                start: start_time_of(pid).unwrap(),
            });
            install.write(&transaction);
        }
        let ready = spec["ready"].as_bool().unwrap();
        let found = close_legacy_rollback(&LegacyRollback {
            update_dir: &install.update_dir,
            state_dir: &install.state_dir,
            installed: spec["installed"].as_str(),
            version: spec["version"].as_str().unwrap(),
            expected_id: spec["expected"].as_str(),
            runtime_ready: &move |_| Box::pin(async move { ready }),
            runner: &System,
        })
        .await;
        let ours = match found {
            Ok(found) => {
                taken += usize::from(found);
                json!({ "result": found })
            }
            // What follows the sentence of the original names the files that are in the way.
            Err(error) => {
                let told = error.to_string();
                json!({ "error": told.split_inclusive("la memoria.").next() })
            }
        };
        assert_eq!(ours, expected[0], "{case:?}");
        // The identities of the processes differ between the sides.
        let without_processes = |install: &Install| {
            install
                .snapshot()
                .into_iter()
                .map(|entry| {
                    let entry = entry.split("\"watchdog\"").next().unwrap();
                    entry.split("\"new_app\":{").next().unwrap().to_owned()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            without_processes(&install),
            without_processes(&theirs),
            "{case:?}"
        );
    }
    // `main.ts` closes this window only on macOS, where the version of a bundle can be read.
    if cfg!(target_os = "macos") {
        assert!(taken >= 5, "the window was closed only {taken} times");
    } else {
        assert_eq!(taken, 0);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_damaged_journal_is_set_aside_only_without_an_old_copy() {
    async fn close(install: &Install) -> Result<bool, hub_desktop::Error> {
        close_legacy_rollback(&LegacyRollback {
            update_dir: &install.update_dir,
            state_dir: &install.state_dir,
            installed: install.installed.to_str(),
            version: "1.0.0",
            expected_id: None,
            runtime_ready: &|_| Box::pin(async { true }),
            runner: &System,
        })
        .await
    }

    let install = swapped_install("0.15.6", "1.0.0");
    let file = journal::journal_file(&install.update_dir);
    let installed = install.installed.to_str();
    let set_aside = |expected| {
        hub_desktop::update::health::set_aside_damaged_journal(
            &install.update_dir,
            installed,
            expected,
        )
    };

    fs::write(&file, "{").unwrap();
    assert!(set_aside(None).unwrap().is_none());
    let told = close(&install).await.unwrap_err().to_string();
    for named in [&file, &install.incoming] {
        assert!(told.contains(named.to_str().unwrap()), "{told}");
    }
    assert!(file.exists() && install.incoming.exists());

    fs::remove_dir_all(&install.incoming).unwrap();
    assert!(set_aside(Some(ID)).unwrap().is_none());
    assert!(!journal::has_damaged_copy(&install.update_dir));
    let first = set_aside(None).unwrap().unwrap();
    assert_eq!(fs::read_to_string(&first).unwrap(), "{");
    assert!(!file.exists() && journal::has_damaged_copy(&install.update_dir));
    assert!(!close(&install).await.unwrap());

    tokio::time::sleep(Duration::from_millis(5)).await;
    fs::write(&file, "[").unwrap();
    let second = set_aside(None).unwrap().unwrap();
    assert_eq!(fs::read_to_string(&second).unwrap(), "[");
    assert!(!first.exists());

    // Days later no transaction can be in course.
    let days_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60);
    let copy = fs::File::options().write(true).open(&second).unwrap();
    copy.set_modified(days_ago).unwrap();
    assert!(!journal::has_damaged_copy(&install.update_dir));
}

/// 1.0.3 does not open while anything of an update is beside it without a journal, as the copy of a
/// download that was cut.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn opens_beside_a_copy_that_was_cut() {
    for (version, opens) in [
        (Some("1.1.0"), true),
        (None, true),
        (Some("0.15.11"), false),
    ] {
        let install = swapped_install("1.0.0", "1.0.0");
        fs::remove_dir_all(&install.incoming).unwrap();
        match version {
            Some(version) => bundle(&install.incoming, version),
            None => fs::create_dir_all(install.incoming.join("Contents/MacOS")).unwrap(),
        }
        let found = close_legacy_rollback(&LegacyRollback {
            update_dir: &install.update_dir,
            state_dir: &install.state_dir,
            installed: install.installed.to_str(),
            version: "1.0.0",
            expected_id: None,
            runtime_ready: &|_| Box::pin(async { true }),
            runner: &System,
        })
        .await;
        assert_eq!(found.ok(), opens.then_some(false), "{version:?}");
        assert!(install.incoming.exists());
    }
}

/// A memory MCP on loopback; the first segment of the path says how it behaves.
fn mcp_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap_or(0) == 0 {
                    return;
                }
                let (mut length, mut authorization) = (0, String::new());
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let Some((name, value)) = line.trim().split_once(':') else {
                        break;
                    };
                    match name.to_ascii_lowercase().as_str() {
                        "content-length" => length = value.trim().parse().unwrap(),
                        "authorization" => value.trim().clone_into(&mut authorization),
                        _ => {}
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let mut parts = first.split(' ');
                let method = parts.next().unwrap();
                let path = parts.next().unwrap();
                let mode = path.split('/').nth(1).unwrap();
                let right_path = path.ends_with("/api/memory/mcp");
                let result = match request["method"].as_str() {
                    Some("initialize") => Some(json!({
                        "protocolVersion": request["params"]["protocolVersion"],
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "memory", "version": "1" },
                    })),
                    Some("tools/list") if mode == "empty" => Some(json!({ "tools": [] })),
                    Some("tools/list") if mode == "broken" => None,
                    Some("tools/list") => Some(json!({
                        "tools": [{ "name": "a", "inputSchema": { "type": "object" } }],
                    })),
                    _ => None,
                };
                if mode == "hang" && request["method"] == "tools/list" {
                    std::thread::sleep(Duration::from_secs(5));
                }
                let (status, body) = if authorization != "tok-of-the-test" || !right_path {
                    ("401 Unauthorized", String::new())
                } else if method != "POST" {
                    ("405 Method Not Allowed", String::new())
                } else if request.get("id").is_none() {
                    ("202 Accepted", String::new())
                } else if let Some(result) = result {
                    let answer = json!({ "jsonrpc": "2.0", "id": request["id"], "result": result });
                    ("200 OK", answer.to_string())
                } else {
                    let answer = json!({ "jsonrpc": "2.0", "id": request["id"],
                        "error": { "code": -32603, "message": "broken" } });
                    ("200 OK", answer.to_string())
                };
                let length = body.len();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                );
            });
        }
    });
    format!("http://{address}")
}

#[tokio::test]
async fn probes_the_memory_as_the_reference() {
    let server = mcp_server();
    let scratch = common::Scratch::new();
    let file = |name: &str, content: &str| {
        let path = scratch.0.join(name);
        fs::write(&path, content).unwrap();
        path
    };
    let good = file("good", " tok-of-the-test\n");
    let cases = [
        ("good", good.clone()),
        ("empty", good.clone()),
        ("broken", good.clone()),
        ("hang", good.clone()),
        ("good", file("wrong", "another")),
        ("good", file("blank", " \n")),
        ("good", scratch.0.join("missing")),
    ];
    let mut scenarios: Vec<Value> = cases
        .iter()
        .map(|(mode, credential)| {
            json!({ "baseUrl": format!("{server}/{mode}"), "credentialPath": credential, "timeoutMs": 1_500 })
        })
        .collect();
    scenarios.push(
        json!({ "baseUrl": "http://127.0.0.1:1", "credentialPath": good, "timeoutMs": 1_500 }),
    );
    let expected = reference(&json!({ "mode": "probe", "scenarios": scenarios }));
    let mut ours = Vec::new();
    for spec in &scenarios {
        let found = probe_memory_mcp(
            spec["baseUrl"].as_str().unwrap(),
            std::path::Path::new(spec["credentialPath"].as_str().unwrap()),
            Duration::from_millis(1_500),
        )
        .await;
        ours.push(json!(found));
    }
    assert_eq!(Value::Array(ours.clone()), expected);
    assert_eq!(ours[0], json!(true));
}
