//! `agenthub-watchdog` against `update-watchdog.js` of 1.0.3 over synthetic bundles, and SIGKILL of
//! the watchdog and of the exchange at each step of an update. Needs `node`, `desktop/dist` and
//! `/usr/bin/cc`.
//!
//! This binary runs without the test harness because it is also the app of the bundles: started
//! from a `Contents/MacOS`, it behaves as `Contents/Resources/fake-app.json` says.

// The harness of this binary is its own: it prints what each scenario gave.
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stdout)]

#[cfg(target_os = "macos")]
mod common;
// Only part of the installation is used here.
#[allow(dead_code)]
#[cfg(target_os = "macos")]
#[path = "common/install.rs"]
mod install;

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    let exe = std::env::current_exe().unwrap();
    if exe.to_str().unwrap().contains(".app") && exe.ends_with("Contents/MacOS/Hub") {
        app::run(&exe);
        return;
    }
    // `ps` words the start times in the language of the process; the app opened from the Finder has
    // none set.
    let spanish = std::env::args().any(|arg| arg == scenarios::SPANISH);
    if !spanish && std::env::var("LC_ALL").as_deref() != Ok("C") {
        let status = std::process::Command::new(&exe)
            .args(std::env::args_os().skip(1))
            .env("LC_ALL", "C")
            .status()
            .unwrap();
        std::process::exit(status.code().unwrap_or(1));
    }
    if std::env::args().any(|arg| arg == "--list") {
        return;
    }
    if spanish {
        scenarios::run_in_spanish();
    } else {
        scenarios::run();
    }
}

#[cfg(target_os = "macos")]
mod app {
    use std::fs;
    use std::io::Write as _;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use hub_desktop::update::contract::{Identity, Phase, Started};
    use hub_desktop::update::health::{HealthDeps, StableHealth, confirm_when_healthy};
    use hub_desktop::update::journal::{self, Patch};
    use hub_desktop::update::recovery::{RecoveryDeps, recover_transaction};
    use hub_desktop::update::watchdog::{
        no_swap_running, proven_gone, same_process, start_time_of,
    };
    use serde_json::{Value, json};

    /// No app of a scenario outlives this.
    const LIFETIME: Duration = Duration::from_secs(90);

    #[derive(Clone, Copy, PartialEq)]
    enum Proof {
        Right,
        CoreAlive,
        OtherVersion,
        Never,
    }

    struct App {
        config: Value,
        installed: String,
        me: Identity,
    }

    impl App {
        fn text(&self, key: &str) -> &str {
            self.config[key].as_str().unwrap()
        }

        fn update_dir(&self) -> &Path {
            Path::new(self.text("updateDir"))
        }

        fn note(&self, line: &str) {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.text("notes"))
                .unwrap();
            let version = self.text("version");
            writeln!(file, "{version} {line}").unwrap();
        }

        /// What any version does first: the recovery of what was cut.
        fn recover(&self) {
            let found = recover_transaction(&RecoveryDeps {
                state_dir: self.text("stateDir"),
                update_dir: self.update_dir(),
                installed: &self.installed,
                version: self.text("version"),
                remove_tree: &|path| fs::remove_dir_all(path),
                pid: self.me.pid,
                alive: &same_process,
                gone: &proven_gone,
                no_swap: &no_swap_running,
                patience: Duration::from_secs(5),
                exchange: Duration::from_secs(30),
                log: &|line| self.note(line),
            });
            self.note(&format!("recovery {}", found.unwrap().name()));
        }

        /// As the app does, it goes on once the watchdog has recorded this process.
        fn wait_for_the_record(&self) {
            let phase = || {
                let found = journal::read_transaction(self.update_dir()).found();
                found.map(|found| found.phase)
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while phase() == Some(Phase::Swapped) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        fn confirm(&self) {
            self.wait_for_the_record();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(async {
                let transaction = journal::read_transaction(self.update_dir())
                    .found()
                    .unwrap();
                let incoming = transaction.paths.incoming.clone();
                let dir = self.update_dir().to_path_buf();
                // As the app does before it counts as healthy, the core is admitted first.
                let mut health = StableHealth::new(move || {
                    let found = journal::read_transaction(&dir).found().unwrap();
                    let next = match found.phase {
                        Phase::Launched => Some(Phase::Admitting),
                        Phase::Admitting => Some(Phase::Admitted),
                        _ => None,
                    };
                    if let Some(next) = next {
                        journal::advance_phase(&dir, &found.id, next, Patch::default()).unwrap();
                    }
                    let admitted = found.phase == Phase::Admitted;
                    Box::pin(async move { admitted })
                });
                health.poll = Duration::from_millis(200);
                health.stable = Duration::from_millis(600);
                let notes = self.text("notes").to_owned();
                let _watching = confirm_when_healthy(HealthDeps {
                    update_dir: self.update_dir().to_path_buf(),
                    transaction,
                    app: self.me.clone(),
                    health,
                    discard_backup: Box::new(move || {
                        Box::pin(async move {
                            // Longer than a poll of the watchdog, as removing a bundle is.
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            fs::remove_dir_all(incoming)?;
                            Ok(())
                        })
                    }),
                    on_confirmed: Box::new(|| Ok(())),
                    on_completed: Box::new(|| {}),
                    log: Arc::new(move |line: &str| {
                        let file = fs::OpenOptions::new().append(true).open(&notes);
                        let _ = file.and_then(|mut file| writeln!(file, "{line}"));
                    }),
                })
                .unwrap();
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
        }

        /// The new version once it admitted work: it only leaves when asked, leaving its proof.
        fn admit(&self, proof: Proof) {
            let drains = proof != Proof::Never;
            let dir = self.update_dir();
            let id = journal::read_transaction(dir).found().unwrap().id;
            let deadline = Instant::now() + Duration::from_secs(10);
            // The watchdog records this process before the app admits anything.
            while journal::read_transaction(dir).found().unwrap().phase != Phase::Launched
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            journal::advance_phase(dir, &id, Phase::Admitting, Patch::default()).unwrap();
            let request = journal::rollback_request_file(dir, &id);
            while drains && !request.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            if drains && request.exists() {
                let core = if proof == Proof::CoreAlive {
                    json!({ "pid": 1, "start": start_time_of(1).unwrap() })
                } else {
                    json!({ "pid": 4_194_305, "start": "gone" })
                };
                let version = if proof == Proof::OtherVersion {
                    "9.9.9"
                } else {
                    self.text("version")
                };
                let ready = json!({
                    "transaction_id": id,
                    "version": version,
                    "app": { "pid": self.me.pid, "start": self.me.start },
                    "core": core,
                });
                let file = journal::rollback_ready_file(dir, &id);
                fs::write(file, ready.to_string()).unwrap();
                std::process::exit(0);
            }
        }
    }

    #[allow(unsafe_code)]
    fn ignore_termination() {
        // SAFETY: setting a signal to be ignored installs no handler and touches no memory.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
    }

    /// Starts a second program of the bundle that does not descend from this one.
    fn detach_helper() {
        let exe = std::env::current_exe().unwrap();
        std::process::Command::new("/bin/sh")
            .args(["-c", r#""$0" >/dev/null 2>&1 &"#])
            .arg(exe)
            .env("FAKE_ROLE", "helper")
            .status()
            .unwrap();
    }

    pub fn run(exe: &Path) {
        if std::env::var("FAKE_ROLE").as_deref() == Ok("helper") {
            std::thread::sleep(LIFETIME);
            return;
        }
        let contents = exe.parent().unwrap().parent().unwrap();
        let config = fs::read(contents.join("Resources/fake-app.json")).unwrap();
        let pid = std::process::id();
        let app = App {
            config: serde_json::from_slice(&config).unwrap(),
            installed: contents.parent().unwrap().to_str().unwrap().to_owned(),
            me: Identity {
                pid,
                start: start_time_of(pid).unwrap(),
            },
        };
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        let transaction = std::env::var("AGENTHUB_UPDATE_TX").unwrap_or_default();
        app.note(&format!("opened {arguments:?} {transaction}"));
        match app.text("behaviour") {
            "healthy" => app.confirm(),
            "crash" => {
                std::thread::sleep(Duration::from_millis(1_500));
                return;
            }
            "silent" => {}
            "detaches" => detach_helper(),
            "stubborn" => ignore_termination(),
            "admits" => app.admit(Proof::Right),
            "admits-core-alive" => app.admit(Proof::CoreAlive),
            "admits-other-version" => app.admit(Proof::OtherVersion),
            "never-drains" => app.admit(Proof::Never),
            "restored" => app.recover(),
            "restored-late" => {
                std::thread::sleep(Duration::from_secs(3));
                app.recover();
            }
            "restored-mute" => {}
            // Lives long enough to be identified before it goes.
            "restored-leaves" => {
                std::thread::sleep(Duration::from_millis(1_500));
                return;
            }
            "restored-wrong" => {
                let dir = app.update_dir();
                let marker = Started {
                    id: transaction.clone(),
                    version: "9.9.9".to_owned(),
                    app: app.me.clone(),
                };
                let file = journal::started_file(dir, &transaction);
                journal::write_json_durable(&file, &marker.to_js()).unwrap();
            }
            other => panic!("unknown behaviour {other}"),
        }
        std::thread::sleep(LIFETIME);
    }
}

#[cfg(target_os = "macos")]
mod scenarios {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    use hub_desktop::update::contract::{Identity, Phase};
    use hub_desktop::update::journal::{self, Patch};
    use hub_desktop::update::recovery::{Recovery, RecoveryDeps, recover_transaction};
    use hub_desktop::update::watchdog::{
        self, Prepare, list_processes, no_swap_running, proven_gone, same_process,
    };
    use serde_json::{Value, json};

    use super::common::repository;
    use super::install::{ID, Install, bundle, steady};

    const WATCHDOG: &str = env!("CARGO_BIN_EXE_agenthub-watchdog");
    const SWAP: &str = env!("CARGO_BIN_EXE_agenthub-swap");
    const MEMORY: &str = "what the person keeps";

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Side {
        Reference,
        Port,
    }

    #[derive(Clone, Copy, Debug)]
    struct Scenario {
        name: &'static str,
        from: &'static str,
        to: &'static str,
        old: &'static str,
        new: &'static str,
        health: u64,
    }

    const fn scenario(name: &'static str, new: &'static str) -> Scenario {
        Scenario {
            name,
            from: "1.0.0",
            to: "1.1.0",
            old: "restored",
            new,
            health: 30_000,
        }
    }

    /// Scratch files shared by every scenario: the reference helper, compiled once.
    fn reference_helper() -> &'static Path {
        static HELPER: OnceLock<PathBuf> = OnceLock::new();
        HELPER.get_or_init(|| {
            let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
            let helper = folder.join(format!("agenthub-swap-c-{}", std::process::id()));
            let compiled = Command::new("/usr/bin/cc")
                .args(["-O2", "-Wall", "-Werror", "-o"])
                .arg(&helper)
                .arg(repository().join("desktop/scripts/agenthub-swap.c"))
                .status()
                .unwrap();
            assert!(compiled.success(), "the reference did not compile");
            helper
        })
    }

    fn executable(source: &Path, target: &Path) {
        if fs::hard_link(source, target).is_err() {
            fs::copy(source, target).unwrap();
        }
    }

    /// A helper that stops before or after the call `n` while `hold-<moment>-<n>` exists.
    fn held_helper(bin: &Path, control: &Path, real: &Path) {
        let control = control.to_str().unwrap();
        let real = real.to_str().unwrap();
        let script = format!(
            r#"#!/bin/sh
dir='{control}'
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo $n > "$dir/calls"
hold() {{
  [ -e "$dir/hold-$1-$n" ] || return 0
  echo $$ > "$dir/reached"
  i=0
  while [ -e "$dir/hold-$1-$n" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
}}
hold before
'{real}' "$@"
code=$?
hold after
exit $code
"#
        );
        let helper = bin.join("agenthub-swap");
        fs::write(&helper, script).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct World {
        install: Install,
        scenario: Scenario,
        control: PathBuf,
        notes: PathBuf,
        log: PathBuf,
        old_app: Child,
        old_identity: Identity,
    }

    impl World {
        fn new(scenario: Scenario, side: Side, held: bool) -> Self {
            let install = Install::new(scenario.from, scenario.to);
            let root = install.root.0.clone();
            let control = root.join("control");
            let notes = root.join("notes.log");
            let log = root.join("watchdog.log");
            fs::create_dir_all(&control).unwrap();
            fs::write(&notes, "").unwrap();
            fs::create_dir_all(root.join("state/memory")).unwrap();
            fs::write(root.join("state/memory/data"), MEMORY).unwrap();
            fs::write(install.update_dir.join("state.json"), r#"{"blacklist":[]}"#).unwrap();
            let this = std::env::current_exe().unwrap();
            for (path, version, behaviour) in [
                (&install.installed, scenario.from, scenario.old),
                (&install.incoming, scenario.to, scenario.new),
            ] {
                bundle(path, version);
                executable(&this, &path.join("Contents/MacOS/Hub"));
                let config = json!({
                    "behaviour": behaviour,
                    "version": version,
                    "stateDir": install.state_dir,
                    "updateDir": install.update_dir,
                    "notes": notes,
                });
                let file = path.join("Contents/Resources/fake-app.json");
                fs::write(file, config.to_string()).unwrap();
            }
            let bin = install.runtime.join("Contents/Resources/bin");
            let real = match side {
                Side::Reference => reference_helper(),
                Side::Port => Path::new(SWAP),
            };
            if held {
                held_helper(&bin, &control, real);
            } else {
                executable(real, &bin.join("agenthub-swap"));
            }
            executable(Path::new(WATCHDOG), &bin.join("agenthub-watchdog"));
            let old_app = Command::new("/bin/sleep").arg("120").spawn().unwrap();
            let old_identity = Identity {
                pid: old_app.id(),
                start: watchdog::start_time_of(old_app.id()).unwrap(),
            };
            Self {
                install,
                scenario,
                control,
                notes,
                log,
                old_app,
                old_identity,
            }
        }

        fn update(&self) -> &Path {
            &self.install.update_dir
        }

        fn advance(&self, phase: Phase, watchdog: Option<&Identity>) {
            let patch = Patch {
                watchdog: watchdog.map(|found| Some(found.clone())),
                ..Patch::default()
            };
            journal::advance_phase(self.update(), ID, phase, patch).unwrap();
        }

        /// The journal as the app leaves it, and the watchdog of the side once it says it is ready.
        fn start(&self, side: Side) -> Identity {
            let transaction = self
                .install
                .transaction(Phase::Staged, self.old_identity.clone());
            self.install.write(&transaction);
            let identity = match side {
                Side::Port => watchdog::prepare(&Prepare {
                    state_dir: &self.install.state_dir,
                    update_dir: self.update(),
                    transaction: &transaction,
                    own: None,
                    timeout: Duration::from_millis(self.scenario.health),
                    log: &self.log,
                    executable_name: "Hub",
                    old_exit: Some(Duration::from_secs(4)),
                    relaunch_confirm: Some(Duration::from_secs(8)),
                    ready_wait: None,
                })
                .unwrap(),
                Side::Reference => self.start_reference(),
            };
            self.advance(Phase::WatchdogReady, Some(&identity));
            identity
        }

        fn start_reference(&self) -> Identity {
            let helper = self
                .install
                .runtime
                .join("Contents/Resources/bin/agenthub-swap");
            let mut child = Command::new("node")
                .arg(repository().join("desktop/dist/update-watchdog.js"))
                .arg("--update-dir")
                .arg(self.update())
                .args(["--state-dir", &self.install.state_dir])
                .args(["--tx", ID])
                .args(["--timeout-ms", &self.scenario.health.to_string()])
                .arg("--log")
                .arg(&self.log)
                .args(["--executable-name", "Hub"])
                .args(["--helper-sha256", &journal::sha256_file(&helper).unwrap()])
                .args(["--old-exit-ms", "4000", "--relaunch-confirm-ms", "8000"])
                .env("AGENTHUB_UPDATE_WATCHDOG", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap();
            let pid = child.id();
            std::thread::spawn(move || child.wait());
            let ready = journal::ready_file(self.update(), ID);
            wait_for("the reference watchdog", || ready.exists());
            Identity {
                pid,
                start: watchdog::start_time_of(pid).unwrap(),
            }
        }

        fn quit_old_app(&mut self) {
            let _ = self.old_app.kill();
            let _ = self.old_app.wait();
        }

        fn notes(&self) -> String {
            fs::read_to_string(&self.notes).unwrap()
        }

        /// Kills, by pid, the apps and watchdogs that still run from this scenario.
        fn end(&mut self) {
            self.quit_old_app();
            let root = self.install.root.0.to_str().unwrap().to_owned();
            for process in list_processes().unwrap() {
                if process.executable.starts_with(&root) {
                    signal(i32::try_from(process.pid).unwrap());
                }
            }
        }

        fn version_of(path: &Path) -> Option<String> {
            path.exists()
                .then(|| journal::bundle_version(path))
                .flatten()
        }

        /// What was left, without processes nor times.
        fn outcome(&self) -> Value {
            let root = self.install.root.0.to_str().unwrap();
            let mut files = serde_json::Map::new();
            for entry in fs::read_dir(self.update()).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_str().unwrap().to_owned();
                if path.is_dir() {
                    continue;
                }
                let text = fs::read_to_string(&path).unwrap();
                let mut held = serde_json::from_str(&text).unwrap_or(Value::String(text));
                without_processes(&mut held);
                let held: Value = serde_json::from_str(&steady(&held.to_string(), root)).unwrap();
                files.insert(name, held);
            }
            let log = fs::read_to_string(&self.log).unwrap_or_default();
            let lines: Vec<String> = log
                .lines()
                .map(|line| steady(&line[line.find("[updater]").unwrap()..], root))
                .collect();
            // The order of what two apps write at once is not part of the outcome, nor whether the
            // watchdog had already left when the restored app looked for it.
            let notes: std::collections::BTreeSet<String> = self
                .notes()
                .lines()
                .map(|line| {
                    steady(line, root)
                        .replace("rolled_back_pending_watchdog", "rolled_back")
                        .replace("rolled_back_cleaned", "rolled_back")
                })
                .collect();
            let apps = format!("{root}/apps/");
            let running = list_processes()
                .unwrap()
                .into_iter()
                .filter(|process| process.executable.starts_with(&apps))
                .count();
            json!({
                "running": running,
                "installed": Self::version_of(&self.install.installed),
                "incoming": Self::version_of(&self.install.incoming),
                "files": files,
                "log": lines,
                "notes": notes,
                "memory": fs::read_to_string(self.install.root.0.join("state/memory/data")).unwrap(),
            })
        }
    }

    fn without_processes(value: &mut Value) {
        match value {
            Value::Object(entries) => {
                for (key, held) in entries {
                    if (key == "pid" && held != &json!(4_194_305)) || key == "start" {
                        *held = json!("*");
                    } else {
                        without_processes(held);
                    }
                }
            }
            Value::Array(entries) => entries.iter_mut().for_each(without_processes),
            _ => {}
        }
    }

    #[allow(unsafe_code)]
    fn signal(pid: i32) {
        // SAFETY: `kill` takes plain integers; a negative pid names the group of a watchdog that
        // this test started as its leader.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }

    fn wait_for(what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready() {
            assert!(Instant::now() < deadline, "{what} did not arrive");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_exit(identity: &Identity) {
        wait_for("the end of the watchdog", || !same_process(identity));
    }

    /// One update without cuts, run until the watchdog of the side ends.
    fn compare(scenario: Scenario, side: Side) -> Value {
        let mut world = World::new(scenario, side, false);
        let identity = world.start(side);
        let update = world.update().to_path_buf();
        let swap_intent = |world: &mut World| {
            world.advance(Phase::SwapIntent, None);
            std::thread::sleep(Duration::from_millis(1_200));
        };
        match scenario.name {
            "old-never-exits" => swap_intent(&mut world),
            "old-exits-before-intent" => world.quit_old_app(),
            "journal-removed" => fs::remove_file(journal::journal_file(&update)).unwrap(),
            "journal-and-stage-removed" => {
                fs::remove_file(journal::journal_file(&update)).unwrap();
                fs::remove_dir_all(&world.install.incoming).unwrap();
            }
            "journal-corrupted" => fs::write(journal::journal_file(&update), "{").unwrap(),
            "helper-changed" => {
                swap_intent(&mut world);
                let helper = world
                    .install
                    .runtime
                    .join("Contents/Resources/bin/agenthub-swap");
                fs::remove_file(&helper).unwrap();
                fs::write(&helper, "#!/bin/sh\nexit 0\n").unwrap();
                fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
                world.quit_old_app();
            }
            "state-unreadable" => {
                swap_intent(&mut world);
                fs::write(update.join("state.json"), "{").unwrap();
                world.quit_old_app();
            }
            "takes-over" => {
                swap_intent(&mut world);
                let (installed, incoming) = (&world.install.installed, &world.install.incoming);
                let spare = world.install.root.0.join("apps/spare");
                fs::rename(installed, &spare).unwrap();
                fs::rename(incoming, installed).unwrap();
                fs::rename(&spare, incoming).unwrap();
                let gone = Identity {
                    pid: 4_194_305,
                    start: "gone".to_owned(),
                };
                world.advance(Phase::Swapped, Some(&gone));
                std::thread::sleep(Duration::from_millis(1_200));
                world.quit_old_app();
            }
            "another-watchdog" => {
                let other = world.old_identity.clone();
                world.advance(Phase::SwapIntent, Some(&other));
            }
            _ => {
                swap_intent(&mut world);
                world.quit_old_app();
            }
        }
        wait_exit(&identity);
        // The app of a confirmed update closes its transaction after the watchdog leaves.
        if matches!(
            scenario.name,
            "healthy" | "healthy-from-0.15" | "takes-over"
        ) {
            wait_for("the confirmation", || {
                world.notes().contains("actualización confirmada")
            });
        }
        let outcome = world.outcome();
        world.end();
        outcome
    }

    fn comparisons() -> Vec<Scenario> {
        vec![
            scenario("healthy", "healthy"),
            Scenario {
                from: "0.15.6",
                to: "1.0.0",
                ..scenario("healthy-from-0.15", "healthy")
            },
            scenario("crash", "crash"),
            Scenario {
                health: 4_000,
                ..scenario("silent", "silent")
            },
            Scenario {
                health: 3_000,
                ..scenario("stubborn", "stubborn")
            },
            Scenario {
                health: 6_000,
                ..scenario("admitted-then-silent", "admits")
            },
            Scenario {
                health: 4_000,
                ..scenario("never-drains", "never-drains")
            },
            Scenario {
                old: "restored-mute",
                health: 3_000,
                ..scenario("restored-mute", "silent")
            },
            Scenario {
                old: "restored-leaves",
                health: 3_000,
                ..scenario("restored-leaves", "silent")
            },
            Scenario {
                old: "restored-wrong",
                health: 3_000,
                ..scenario("restored-wrong", "silent")
            },
            Scenario {
                from: "0.15.6",
                to: "1.0.0",
                health: 3_000,
                ..scenario("memory-upgrade-silent", "silent")
            },
            scenario("old-never-exits", "healthy"),
            scenario("old-exits-before-intent", "healthy"),
            scenario("journal-removed", "healthy"),
            scenario("journal-and-stage-removed", "healthy"),
            scenario("journal-corrupted", "healthy"),
            scenario("helper-changed", "healthy"),
            Scenario {
                health: 4_000,
                ..scenario("detached-helper", "detaches")
            },
            Scenario {
                health: 6_000,
                ..scenario("core-still-alive", "admits-core-alive")
            },
            Scenario {
                health: 6_000,
                ..scenario("proof-of-another-version", "admits-other-version")
            },
            Scenario {
                health: 3_000,
                ..scenario("state-unreadable", "silent")
            },
            scenario("takes-over", "healthy"),
            scenario("another-watchdog", "healthy"),
        ]
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Killed {
        Watchdog,
        Helper,
        Both,
    }

    #[derive(Clone, Copy, Debug)]
    enum Point {
        Ready,
        Intent,
        /// Before or after the exchange of the call `.1` of the helper: 1 forward, 2 back.
        Exchange(&'static str, u8, Killed),
        Launched,
        Restoring,
    }

    fn cuts() -> Vec<Point> {
        let mut cuts = vec![
            Point::Ready,
            Point::Intent,
            Point::Launched,
            Point::Restoring,
        ];
        for moment in ["before", "after"] {
            for call in [1, 2] {
                for killed in [Killed::Watchdog, Killed::Helper, Killed::Both] {
                    cuts.push(Point::Exchange(moment, call, killed));
                }
            }
        }
        cuts
    }

    /// A whole app: the old one or the new one, with its executable.
    fn whole(world: &World, point: Point) -> String {
        let installed = &world.install.installed;
        let version = World::version_of(installed).unwrap_or_else(|| panic!("{point:?}: no app"));
        assert!(
            [world.scenario.from, world.scenario.to].contains(&version.as_str()),
            "{point:?}: {version}"
        );
        assert!(installed.join("Contents/MacOS/Hub").is_file(), "{point:?}");
        let config = fs::read(installed.join("Contents/Resources/fake-app.json")).unwrap();
        let config: Value = serde_json::from_slice(&config).unwrap();
        assert_eq!(config["version"], json!(version), "{point:?}");
        let data = world.install.root.0.join("state/memory/data");
        assert_eq!(fs::read_to_string(data).unwrap(), MEMORY, "{point:?}");
        version
    }

    /// The recovery that the installed version runs at its next start.
    fn recover(world: &World) -> Recovery {
        let installed = world.install.installed.to_str().unwrap();
        let version = World::version_of(&world.install.installed).unwrap();
        recover_transaction(&RecoveryDeps {
            state_dir: &world.install.state_dir,
            update_dir: world.update(),
            installed,
            version: &version,
            remove_tree: &|path| fs::remove_dir_all(path),
            pid: std::process::id(),
            alive: &same_process,
            gone: &proven_gone,
            no_swap: &no_swap_running,
            patience: Duration::from_secs(5),
            exchange: Duration::from_secs(30),
            log: &|_| {},
        })
        .unwrap()
    }

    fn cut(point: Point) -> String {
        let rolls_back = matches!(point, Point::Restoring | Point::Exchange(_, 2, _));
        let scenario = Scenario {
            old: if matches!(point, Point::Restoring) {
                "restored-late"
            } else {
                "restored"
            },
            health: if rolls_back { 3_000 } else { 30_000 },
            ..scenario(
                "cut",
                if rolls_back || matches!(point, Point::Launched) {
                    "silent"
                } else {
                    "healthy"
                },
            )
        };
        let mut world = World::new(scenario, Side::Port, true);
        if let Point::Exchange(moment, call, _) = point {
            fs::write(world.control.join(format!("hold-{moment}-{call}")), "").unwrap();
        }
        let identity = world.start(Side::Port);
        let group = -i32::try_from(identity.pid).unwrap();
        let alone = -group;
        match point {
            Point::Ready => signal(group),
            Point::Intent => {
                world.advance(Phase::SwapIntent, None);
                std::thread::sleep(Duration::from_millis(1_200));
                signal(group);
            }
            _ => {
                world.advance(Phase::SwapIntent, None);
                std::thread::sleep(Duration::from_millis(1_200));
                world.quit_old_app();
            }
        }
        match point {
            Point::Ready | Point::Intent => {}
            Point::Launched => {
                wait_for("the new app", || world.notes().contains("1.1.0 opened"));
                wait_for("the launched phase", || {
                    journal::read_transaction(world.update())
                        .found()
                        .is_some_and(|found| found.phase == Phase::Launched)
                });
                signal(group);
            }
            Point::Restoring => {
                wait_for("the restored app", || {
                    world.notes().contains("1.0.0 opened")
                });
                signal(alone);
            }
            Point::Exchange(moment, call, killed) => {
                let reached = world.control.join("reached");
                wait_for("the helper", || {
                    fs::read_to_string(&reached).is_ok_and(|text| text.ends_with('\n'))
                });
                let helper: i32 = fs::read_to_string(&reached)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let release = || {
                    fs::remove_file(world.control.join(format!("hold-{moment}-{call}"))).unwrap();
                };
                match killed {
                    Killed::Watchdog => {
                        signal(alone);
                        wait_exit(&identity);
                        // The helper goes on by itself.
                        release();
                        wait_for("the end of the helper", || {
                            watchdog::start_time_of(u32::try_from(helper).unwrap()).is_none()
                        });
                    }
                    Killed::Helper => {
                        signal(helper);
                        // The watchdog goes on and ends by itself.
                        wait_exit(&identity);
                    }
                    Killed::Both => signal(group),
                }
            }
        }
        wait_exit(&identity);
        if matches!(point, Point::Restoring) {
            wait_for("the recovery of the restored app", || {
                world.notes().contains("1.0.0 recovery")
            });
        }
        let cut = whole(&world, point);
        let journal = journal::read_transaction(world.update()).found();
        let phase = journal.map(|found| found.phase.name());
        world.quit_old_app();

        // The next start of what is installed, twice: the recovery repeats without harm.
        let first = recover(&world);
        let version = whole(&world, point);
        let second = recover(&world);
        assert_eq!(whole(&world, point), version, "{point:?}");
        assert_eq!(version, cut, "{point:?}: the recovery exchanged the apps");
        // Without a confirmation the version that was replaced is still at hand.
        let incoming = World::version_of(&world.install.incoming);
        let confirmed = world.notes().contains("actualización confirmada");
        if version == world.scenario.to && !confirmed {
            assert_eq!(
                incoming.as_deref(),
                Some(world.scenario.from),
                "{point:?}: the backup is gone"
            );
        }
        let summary = format!(
            "{point:?}: phase {phase:?}, app v{version}, backup {incoming:?}, recovery {} then {}",
            first.name(),
            second.name()
        );
        world.end();
        summary
    }

    /// The person opens the app from its icon between its end and the exchange. 1.0.3 only looks for
    /// the app that began the update, and exchanges the bundle of the one that runs.
    fn opened_again() {
        let scenario = Scenario {
            old: "restored-late",
            health: 6_000,
            ..scenario("opened again", "healthy")
        };
        let mut world = World::new(scenario, Side::Port, false);
        let watchdog = world.start(Side::Port);
        world.advance(Phase::SwapIntent, None);
        std::thread::sleep(Duration::from_millis(1_200));
        world.quit_old_app();
        let mut opened = Command::new(world.install.installed.join("Contents/MacOS/Hub"))
            .spawn()
            .unwrap();
        wait_exit(&watchdog);
        wait_for("the recovery of the app opened again", || {
            world.notes().contains("1.0.0 recovery")
        });
        let notes = world.notes();
        assert!(notes.contains("1.0.0 recovery cleaned"), "{notes}");
        assert!(!notes.contains("1.1.0"), "{notes}");
        assert!(opened.try_wait().unwrap().is_none(), "{notes}");
        let installed = World::version_of(&world.install.installed);
        assert_eq!(installed.as_deref(), Some("1.0.0"), "{notes}");
        assert!(!world.install.incoming.exists(), "{notes}");
        let state = fs::read_to_string(world.update().join("state.json")).unwrap();
        assert_eq!(state, r#"{"blacklist":[]}"#, "{notes}");
        let _ = opened.kill();
        let _ = opened.wait();
        world.end();
        println!("test opened_again ... ok");
    }

    /// The same, between the last look of the watchdog and the exchange: with an app that does not
    /// end when it is asked to, and with one that by then wants to cancel the exchange.
    fn opened_meanwhile(old: &'static str) {
        let scenario = Scenario {
            old,
            health: 20_000,
            ..scenario("opened meanwhile", "healthy")
        };
        let mut world = World::new(scenario, Side::Port, true);
        let hold = world.control.join("hold-before-1");
        fs::write(&hold, "").unwrap();
        let watchdog = world.start(Side::Port);
        world.advance(Phase::SwapIntent, None);
        world.quit_old_app();
        wait_for("the helper", || world.control.join("reached").exists());
        let mut opened = Command::new(world.install.installed.join("Contents/MacOS/Hub"))
            .spawn()
            .unwrap();
        wait_for("the app opened again", || {
            world.notes().contains("1.0.0 opened [] ")
        });
        std::thread::sleep(Duration::from_secs(1));
        fs::remove_file(&hold).unwrap();
        let ended = std::thread::spawn(move || opened.wait());
        wait_exit(&watchdog);
        let notes = world.notes();
        assert!(ended.is_finished(), "{notes}");
        assert!(
            notes.contains(&format!("1.1.0 opened [] {ID}")),
            "with its window: {notes}"
        );
        assert_eq!(notes.matches(" opened ").count(), 2, "{notes}");
        let installed = World::version_of(&world.install.installed);
        assert_eq!(installed.as_deref(), Some("1.1.0"), "{notes}");
        let outcome = world.outcome();
        assert_eq!(outcome["running"], 1, "{outcome:#}");
        let log = outcome["log"].to_string();
        assert!(log.contains("versión nueva confirmada"), "{log}");
        world.end();
        println!("test opened_meanwhile::{old} ... ok");
    }

    /// The new version confirmed its health and removed the backup and the journal before the next
    /// look of the watchdog. 1.0.3 writes that the outcome is ambiguous.
    fn closed_between_looks() {
        let mut world = World::new(scenario("closed", "silent"), Side::Port, true);
        let watchdog = world.start(Side::Port);
        world.advance(Phase::SwapIntent, None);
        world.quit_old_app();
        let phase = || journal::read_transaction(world.update()).found();
        wait_for("the new version", || {
            phase().is_some_and(|found| found.phase == Phase::Launched)
        });
        fs::remove_dir_all(&world.install.incoming).unwrap();
        journal::clear_transaction_files(world.update(), ID).unwrap();
        wait_exit(&watchdog);
        let log = world.outcome()["log"].to_string();
        assert!(log.contains("versión nueva confirmada"), "{log}");
        assert!(!log.contains("ambiguo"), "{log}");
        world.end();
        println!("test closed_between_looks ... ok");
    }

    /// Why the watchdog is not left running, with the texts of the port.
    fn preparation_failures() {
        let world = World::new(scenario("preparation", "healthy"), Side::Port, false);
        let transaction = world
            .install
            .transaction(Phase::Staged, world.old_identity.clone());
        world.install.write(&transaction);
        let binary = world
            .install
            .runtime
            .join("Contents/Resources/bin/agenthub-watchdog");
        let own = world.install.root.0.join("own");
        fs::create_dir_all(&own).unwrap();
        fs::copy(&binary, own.join("agenthub-watchdog")).unwrap();
        let prepare_with = |own: Option<&Path>, seconds: u64| {
            watchdog::prepare(&Prepare {
                state_dir: &world.install.state_dir,
                update_dir: world.update(),
                transaction: &transaction,
                own,
                timeout: Duration::from_secs(1),
                log: &world.log,
                executable_name: "Hub",
                old_exit: None,
                relaunch_confirm: None,
                ready_wait: Some(Duration::from_secs(seconds)),
            })
        };
        let script = |body: &str| {
            fs::remove_file(&binary).unwrap();
            fs::write(&binary, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        };
        script("exit 1");
        assert_eq!(
            prepare_with(None, 10).unwrap_err(),
            "el vigía terminó antes de quedar listo"
        );
        script("sleep 30");
        assert_eq!(
            prepare_with(None, 1).unwrap_err(),
            "el vigía no confirmó que está listo"
        );
        fs::remove_file(&binary).unwrap();
        assert_eq!(
            prepare_with(None, 1).unwrap_err(),
            "el runtime anterior no trae agenthub-watchdog"
        );
        // The runtime of 1.0.x has none: the one of the app that runs takes its place.
        let ready = prepare_with(Some(&own), 10).unwrap();
        assert!(same_process(&ready));
        signal(-i32::try_from(ready.pid).unwrap());
        wait_exit(&ready);
        let mut world = world;
        world.end();
        println!("test preparation_failures ... ok");
    }

    /// Runs the port alone, under a language in which 1.0.3 does not read the dates of `ps`.
    pub const SPANISH: &str = "--spanish";

    pub fn run_in_spanish() {
        let found: Vec<(&str, Value)> = std::thread::scope(|scope| {
            let running: Vec<_> = comparisons()
                .into_iter()
                .map(|scenario| {
                    (
                        scenario.name,
                        scope.spawn(move || compare(scenario, Side::Port)),
                    )
                })
                .collect();
            running
                .into_iter()
                .map(|(name, outcome)| (name, outcome.join().unwrap()))
                .collect()
        });
        for (name, outcome) in found {
            println!("outcome\t{name}\t{outcome}");
        }
    }

    /// Every scenario ends under `LANG=es_AR.UTF-8` as it ends without a language.
    fn same_in_spanish(expected: &[(&str, Value)], failed: &mut Vec<String>) {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg(SPANISH)
            .env_remove("LC_ALL")
            .env("LANG", "es_AR.UTF-8")
            .stderr(Stdio::inherit())
            .output()
            .unwrap();
        let printed = String::from_utf8(output.stdout).unwrap();
        let found: std::collections::HashMap<&str, Value> = printed
            .lines()
            .filter_map(|line| line.strip_prefix("outcome\t")?.split_once('\t'))
            .map(|(name, outcome)| (name, serde_json::from_str(outcome).unwrap()))
            .collect();
        for (name, outcome) in expected {
            if found.get(name) == Some(outcome) {
                println!("test same_in_spanish::{name} ... ok");
            } else {
                let found = found.get(name).cloned().unwrap_or_default();
                println!(
                    "test same_in_spanish::{name} ... FAILED\nwithout language: {outcome:#}\nes_AR: {found:#}"
                );
                failed.push(format!("es_AR {name}"));
            }
        }
    }

    pub fn run() {
        reference_helper();
        std::thread::scope(|scope| {
            scope.spawn(preparation_failures);
            scope.spawn(opened_again);
            scope.spawn(closed_between_looks);
            scope.spawn(|| opened_meanwhile("stubborn"));
            scope.spawn(|| opened_meanwhile("restored"));
        });
        let mut failed = Vec::new();
        let mut ported = Vec::new();
        std::thread::scope(|scope| {
            let compared: Vec<_> = comparisons()
                .into_iter()
                .map(|scenario| {
                    let reference = scope.spawn(move || compare(scenario, Side::Reference));
                    let port = scope.spawn(move || compare(scenario, Side::Port));
                    (scenario, reference, port)
                })
                .collect();
            for (scenario, reference, port) in compared {
                let name = scenario.name;
                match (reference.join(), port.join()) {
                    (Ok(reference), Ok(port)) if reference == port => {
                        ported.push((name, port.clone()));
                        println!(
                            "test same_as_reference::{name} ... ok (installed {}, {} log lines)",
                            port["installed"],
                            port["log"].as_array().unwrap().len()
                        );
                    }
                    (Ok(reference), Ok(port)) => {
                        println!(
                            "test same_as_reference::{name} ... FAILED\nreference: {reference:#}\nport: {port:#}"
                        );
                        failed.push(name.to_owned());
                    }
                    _ => failed.push(name.to_owned()),
                }
            }
        });
        same_in_spanish(&ported, &mut failed);
        std::thread::scope(|scope| {
            let cut: Vec<_> = cuts()
                .into_iter()
                .map(|point| (point, scope.spawn(move || cut(point))))
                .collect();
            for (point, found) in cut {
                match found.join() {
                    Ok(summary) => println!("test sigkill ... ok {summary}"),
                    Err(_) => failed.push(format!("{point:?}")),
                }
            }
        });
        let _ = fs::remove_file(reference_helper());
        assert!(failed.is_empty(), "failed: {failed:?}");
        println!("test result: ok");
    }
}
