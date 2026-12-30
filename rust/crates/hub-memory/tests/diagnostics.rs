//! What leaves the machine: redaction, logs and the draft of an issue, against 1.0.3. Needs `node`
//! and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::{AllOn, context, fixtures, repository};
use hub_js::{JsValue, utf16_len};
use hub_memory::clis::{Cli, Programs};
use hub_memory::log::{Log, tail};
use hub_memory::report::{Problem, build};
use hub_memory::store::Store;
use hub_memory::system::System;
use hub_memory::{Call, Caller, Cancel, Module, Registry, Scope, Signals, redact};
use serde_json::{Value, json};

const HOME: &str = "/Users/Ana Pérez";

struct Silent;

impl Signals for Silent {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

fn folder(name: &str) -> PathBuf {
    let id = std::process::id();
    let folder = std::env::temp_dir().join(format!("hub-diagnostics-{name}-{id}"));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn reference(memory: &Path, case: &Value) -> Value {
    let file = memory.join("case.json");
    std::fs::write(&file, serde_json::to_vec(case).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("diagnostics-reference.mjs"))
        .args([memory, &file])
        .env("REPOSITORY", repository())
        .env_remove("AGENTHUB_LOG_DIR")
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Pieces of credentials, separators and prose in any order.
fn random_texts(count: u32) -> Vec<String> {
    const PIECES: [&str; 61] = [
        "AKIA",
        "IOSFODNN7EXAMPLE",
        "ghp_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "AIza",
        "ya29.",
        "sk-",
        "ant-",
        "rk_live_",
        "eyJ",
        ".",
        "abcdefghij",
        "0123456789",
        "ABCDEFGHIJKLMNOPQRST",
        "https://",
        "user",
        ":",
        "@",
        "example.com",
        "/",
        "password",
        "Contraseña",
        "clave",
        "client_secret",
        "api key",
        "access-token",
        "token",
        "authorization",
        "set-cookie",
        "=",
        " = ",
        ": ",
        "\"",
        "'",
        "\\\"",
        " ",
        "\n",
        "\t",
        "\u{a0}",
        "Bearer ",
        "Basic",
        "a1",
        "x",
        "definir alcance",
        "ñandú",
        "Ñ",
        "K",
        "ana@example.com",
        "{",
        "}",
        ",",
        ";",
        "&",
        "/Users/Ana Pérez",
        "/users/ana%20p%C3%A9rez",
        "\\Users\\ana pérez",
        "[secreto omitido]",
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----END RSA PRIVATE KEY-----",
    ];
    let mut seed = 20_261_230_u64;
    let mut next = |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % below as u64).unwrap()
    };
    (0..count)
        .map(|_| (0..=next(14)).map(|_| PIECES[next(PIECES.len())]).collect())
        .collect()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn problem(value: &Value) -> Problem<'_> {
    let pairs = |key: &str| {
        let entries = value[key].as_object().into_iter().flatten();
        entries
            .map(|(name, value)| (name.as_str(), text(value).to_owned()))
            .collect()
    };
    let lines = |log: &Value| {
        let lines = log["lines"].as_array().unwrap().iter();
        lines.map(|line| text(line).to_owned()).collect()
    };
    let logs = value["logs"].as_array().unwrap().iter();
    Problem {
        title: text(&value["title"]).to_owned(),
        summary: text(&value["summary"]).to_owned(),
        error: text(&value["error"]).to_owned(),
        environment: pairs("environment"),
        details: pairs("details"),
        logs: logs.map(|log| (text(&log["name"]), lines(log))).collect(),
    }
}

fn case() -> Value {
    let mut texts = random_texts(4000);
    texts.extend(
        [
            "Clave: definir alcance, clave: Abc-123 y password=\"corta1\"",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789 clave: ñandúes token: Ñandúes",
            "postgres://ana:s3creta@db/app {\"refresh_token\":\"a\\\"b\",\"n\":1}",
            "file:///Users/Ana%20P%C3%A9rez/x y /USERS/ANA PÉREZ/y",
        ]
        .map(str::to_owned),
    );
    let log = |name: &str, count: usize, line: &str| {
        let lines: Vec<String> = (0..count).map(|n| format!("{n} {line}")).collect();
        json!({ "name": name, "lines": lines })
    };
    let long = "x".repeat(10_000);
    let line = "y".repeat(60);
    let problem = |error: &str, details: Value, logs: Value| {
        json!({ "title": "Falla Bearer private123 de ana@example.com", "summary": "a\n```\nb",
            "error": error, "environment": { "Versión": "1", "Ruta": format!("{HOME}/x") },
            "details": details, "logs": logs })
    };
    json!({
        "home": HOME,
        "texts": texts,
        "files": ["a.pem", "A.KEY", ".env", ".env.local", "env", "id_rsa", "my_id_rsa", "a.pem.txt",
            "terraform.tfstate", "id_ed25519", "b.environment"],
        "problems": [
            problem("```\nfin", json!({}), json!([])),
            problem("e", json!({ "Paso": "1" }), json!([log("a", 250, "l"), log("vacío", 0, "")])),
            problem("e", json!({ "Paso": "1" }), json!([log("a", 90, &line), log("b", 3, "m")])),
            problem("e", json!({}), json!([log("a", 130, &line)])),
            problem(&long, json!({}), json!([log("a", 3, "l")])),
        ],
        "rows": [
            "INSERT INTO process_incidents(id,subject_kind,subject_id,generation,cause,action,observed_at,detail,member_id) VALUES('i1','fleet_member','m1','g1','hub_restart','terminated','2026-03-01T10:00:00.000Z','{}','m1'),('i2','schedule_run','r1',NULL,'deadline_exceeded','already_exited','2026-03-01T10:05:00.000Z','{}',NULL),('i3','fleet_member','m3','g','hub_restart','terminated','2026-03-03T10:05:00.000Z','{}',NULL)",
        ],
        "events": [
            ["fleet", "runtime", { "member_id": "m-1", "state": "running", "count": 3, "ok": true,
                "none": null, "list": [1], "Bad": 1, "ts": "x", "event": "y",
                "cause": "password=abc123def y más" }],
            ["fleet", "long", { "cause": "é".repeat(600) }],
            ["Fleet", "runtime", {}],
            ["fleet", "no-valido", {}],
            ["service", "start", { "pid": 1.5, "text": "é".repeat(600), "a": long, "b": long,
                "c": long, "d": long, "e": long, "f": long, "g": long, "h": long, "i": long }],
            ["service", "many", (0..40).map(|n| (format!("k{n}"), n.into()))
                .collect::<serde_json::Map<String, Value>>()],
        ],
        "filled": [["core.log", format!("{}\n", "p".repeat(99)).repeat(20_970)],
            ["core.log.1", "old\n"]],
        "lines": [["\n  \r\nuna\r\ndos token=abcdef1\n", 1], ["á".repeat(40_000), 2],
            [format!("{}fin", "z".repeat(70_000)), 1]],
    })
}

#[test]
fn a_text_leaves_without_what_1_0_3_removes() {
    let (memory, case) = (folder("text"), case());
    let mut asked = case.clone();
    asked["calls"] = json!([]);
    let expected = reference(&memory, &asked);
    let home = Path::new(HOME);
    for (at, given) in case["texts"].as_array().unwrap().iter().enumerate() {
        let given = text(given);
        let (clean, count) = redact::secrets(given);
        let secrets = json!({ "text": clean, "count": count });
        assert_eq!(secrets, expected["secrets"][at], "{given:?}");
        let diagnostics = redact::diagnostics(given);
        assert_eq!(diagnostics, expected["diagnostics"][at], "{given:?}");
        let report = redact::report(given, Some(home));
        assert_eq!(report, expected["reports"][at], "{given:?}");
    }
    let changed = expected["secrets"].as_array().unwrap().iter();
    assert!(changed.filter(|answer| answer["count"] != 0).count() > 200);
    for (at, name) in case["files"].as_array().unwrap().iter().enumerate() {
        assert_eq!(
            redact::is_secret_file(text(name)),
            expected["files"][at],
            "{name}"
        );
    }
    for (at, given) in case["problems"].as_array().unwrap().iter().enumerate() {
        let report = build(&problem(given), home);
        assert_eq!(report.json().to_serde(), expected["problems"][at]);
        assert!(utf16_len(&report.url) <= 7000);
    }

    let log = Log::new(&memory.join("ours/hub.log"));
    for event in case["events"].as_array().unwrap() {
        let fields = event[2].as_object().unwrap().iter();
        let fields: Vec<(&str, JsValue)> = fields
            .map(|(key, value)| (key.as_str(), JsValue::from(value)))
            .collect();
        log.event(text(&event[0]), text(&event[1]), &fields);
    }
    let untimed = |line: &str| {
        let mut event: Value = serde_json::from_str(line).unwrap();
        assert!(event["ts"].take().is_string());
        event.to_string()
    };
    let ours: Vec<String> = tail(log.path(), 10)
        .iter()
        .map(|line| untimed(line))
        .collect();
    let theirs = expected["log"].as_array().unwrap().iter();
    let theirs: Vec<String> = theirs.map(|line| untimed(text(line))).collect();
    assert_eq!(ours, theirs);
    assert_eq!(ours.len(), 4);

    let rotated = memory.join("ours-rotation");
    std::fs::create_dir_all(&rotated).unwrap();
    for file in case["filled"].as_array().unwrap() {
        std::fs::write(rotated.join(text(&file[0])), text(&file[1])).unwrap();
    }
    let log = Log::new(&rotated.join("core.log"));
    for entry in case["lines"].as_array().unwrap() {
        for _ in 0..entry[1].as_u64().unwrap() {
            log.write(text(&entry[0]), "[prefix] ");
        }
    }
    let entries = std::fs::read_dir(&rotated).unwrap().flatten();
    let named = entries.filter(|entry| !entry.file_name().to_str().unwrap().starts_with('.'));
    let mut sizes: Vec<u64> = named.map(|entry| entry.metadata().unwrap().len()).collect();
    sizes.sort_unstable();
    assert_eq!(json!(sizes), expected["sizes"]);
    assert_eq!(sizes.len(), 3);
    let last: Vec<String> = tail(log.path(), 5)
        .iter()
        .map(|line| line[24..].to_owned())
        .collect();
    assert_eq!(json!(last), expected["tail"]);
    std::fs::remove_dir_all(memory).unwrap();
}

#[test]
fn a_folder_of_logs_keeps_its_budget() {
    let folder = folder("budget");
    let segment = |name: &str, megabytes: u64| {
        let file = std::fs::File::create(folder.join(name)).unwrap();
        file.set_len(megabytes * 1024 * 1024).unwrap();
    };
    for name in [
        "core.log.1",
        "core.log.1000",
        "daemon.log.2000",
        "core.log.3000",
    ] {
        segment(name, 15);
    }
    segment("daemon.log", 15);
    segment("other.txt", 90);
    let log = Log::new(&folder.join("core.log"));
    for _ in 0..6 {
        log.write(&"á".repeat(30_000), "");
    }
    let left = |name: &str| folder.join(name).exists();
    let kept = [
        "core.log.1",
        "daemon.log",
        "core.log",
        "core.log.3000",
        "other.txt",
    ];
    assert!(kept.into_iter().all(left));
    assert!(!left("core.log.1000") && !left("daemon.log.2000"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder.join("core.log")), 0o600);
        // A log that is a link is neither followed nor replaced.
        let (target, link) = (folder.join("target"), folder.join("linked.log"));
        std::fs::write(&target, "").unwrap();
        symlink(&target, &link).unwrap();
        Log::new(&link).write("line", "");
        assert_eq!(std::fs::read(&target).unwrap(), b"");
        assert!(tail(&link, 5).is_empty());
    }
    std::fs::remove_dir_all(folder).unwrap();
}

fn call(input: &Value) -> Call {
    Call {
        operation: "diagnostic_report".to_owned(),
        raw: Some(JsValue::from(input)),
        input: Value::Null,
        caller: Caller {
            actor: "user".to_owned(),
            agent: None,
        },
        scope: Scope::default(),
        cancel: Cancel::never(),
    }
}

#[tokio::test]
async fn the_draft_of_an_issue_says_what_the_one_of_1_0_3_says() {
    let (theirs, ours) = (folder("theirs"), folder("ours"));
    let hour = ["2026-03-01T09:59:00Z", "2026-03-01T11:00:00.5Z"];
    let given = |title: Value, window: [&str; 2]| {
        json!({ "summary": " No abre $(x) «ya»\nsegunda ", "observed": "Bearer abc.def", "steps":
            "1. abrir", "from": window[0], "to": window[1], "title": title })
    };
    let mut untitled = given("x".into(), hour);
    untitled.as_object_mut().unwrap().remove("title");
    let mut emoji = untitled.clone();
    emoji["summary"] = "😀".into();
    emoji["expected"] = "que abra".into();
    let calls = json!([
        given("Un 'título' con `$comillas` y ana@example.com".into(), hour),
        untitled,
        emoji,
        given("😀".into(), hour),
        given(
            "x".into(),
            ["2026-03-01T00:00:00Z", "2026-03-02T00:00:00.001Z"]
        ),
        given("x".into(), ["2026-03-01T00:00:00Z", "2026-03-01T00:00:00Z"]),
        given("x".into(), ["2026-03-01", "2026-03-01T00:00:00+02:00"]),
        given("".into(), hour),
    ]);
    let mut asked = case();
    for key in ["texts", "problems", "files", "events", "lines", "filled"] {
        asked[key] = json!([]);
    }
    asked["calls"] = calls.clone();
    let events = [
        json!({ "ts": "2026-03-01T10:00:00.000Z", "component": "fleet", "event": "runtime",
            "state": "running", "private": "x", "cause": "dos palabras", "count": 2 }),
        json!({ "ts": "2026-03-01T12:00:00.000Z", "component": "fleet", "event": "after" }),
        json!({ "component": "fleet", "event": "untimed" }),
        json!("text"),
    ];
    let log = events.map(|event| event.to_string()).join("\n") + "\nnot json\n";
    for memory in [&theirs, &ours] {
        std::fs::create_dir_all(memory.join("logs")).unwrap();
        std::fs::write(memory.join("logs/hub.log"), &log).unwrap();
    }
    let expected = reference(&theirs, &asked);

    let mut context = context(&ours, Arc::new(AllOn), Arc::new(Silent));
    let mut host = context.host.as_ref().clone();
    host.home = std::env::home_dir().unwrap();
    context.host = Arc::new(host);
    for row in asked["rows"].as_array().unwrap() {
        let row = text(row).to_owned();
        context.db.query(row, vec![]).await.unwrap();
    }
    for (cli, path) in Cli::ALL.iter().zip(expected["clis"].as_array().unwrap()) {
        let found = Programs::here(&context.host.home).cli(*cli);
        assert_eq!(json!(found), *path);
    }
    let store = Store::new(context.clone());
    let system = Arc::new(System::new(store.clone(), None));
    let modules: Vec<Arc<dyn Module>> = vec![system];
    let registry = Registry::new(modules, Arc::new(store), Arc::new(AllOn), || {}).unwrap();

    // The Node of the Hub is not part of this one, and each names its system.
    let comparable = |report: &Value| {
        let public = |body: &str| {
            let own = ["- Node: ", "- Sistema: "];
            let lines = body.split('\n');
            lines
                .filter(|line| !own.iter().any(|own| line.starts_with(own)))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut report = report.clone();
        if report["refused"].is_null() {
            let url = url::Url::parse(text(&report["url"])).unwrap();
            let query: Vec<String> = url.query_pairs().map(|(_, value)| public(&value)).collect();
            report["url"] = json!(query);
            report["text"] = public(text(&report["text"])).into();
            report["body_file"].take();
        }
        report
    };
    let mut drafts = Vec::new();
    for (at, input) in calls.as_array().unwrap().iter().enumerate() {
        let answer = match registry.call(call(input)).await {
            Ok(report) => report.to_serde(),
            Err(error) => json!({ "refused": [error.status, error.message] }),
        };
        let theirs = &expected["calls"][at];
        assert_eq!(comparable(&answer), comparable(theirs), "{input}");
        if let Some(file) = answer["body_file"].as_str() {
            assert_eq!(
                std::fs::read_to_string(file).unwrap(),
                text(&answer["text"])
            );
            assert!(theirs["body_file"].is_string());
            drafts.push(PathBuf::from(file));
        }
    }
    assert_eq!(drafts.len(), 4);
    assert!(text(&expected["calls"][0]["text"]).contains("\"state\":\"running\""));

    let drafts_folder = ours.join("issue-drafts");
    let hour = Duration::from_secs(3600);
    let old = |path: &Path| {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - hour).unwrap();
    };
    old(&drafts[0]);
    let other = drafts_folder.join("notes.md");
    std::fs::write(&other, "").unwrap();
    old(&other);
    // Another hub over the same memory, as after a restart.
    let system = System::new(Store::new(context.clone()), None);
    system.tidy().await.unwrap();
    let gone = async |path: &Path| {
        while path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), gone(&drafts[0]))
        .await
        .unwrap();
    assert!(drafts[1..].iter().all(|draft| draft.exists()) && other.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&drafts_folder), mode(&drafts[1])), (0o700, 0o600));
        // The folder of drafts is never the one a link points to.
        let elsewhere = ours.join("elsewhere");
        std::fs::rename(&drafts_folder, &elsewhere).unwrap();
        symlink(&elsewhere, &drafts_folder).unwrap();
        let before = std::fs::read_dir(&elsewhere).unwrap().count();
        let report = registry.call(call(&calls[0])).await.unwrap();
        assert!(report.get("body_file").is_none() && report.get("url").is_some());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), before);
    }
    context.db.close();
    for memory in [theirs, ours] {
        std::fs::remove_dir_all(memory).unwrap();
    }
}

/// Every place in turn: with the programs of all the places after it, it has to win.
#[test]
fn the_programs_are_found_where_1_0_3_finds_them() {
    let base = folder("programs");
    let exe = std::env::consts::EXE_SUFFIX;
    let places = [
        "path-1",
        "path-2",
        "home/.opencode/bin",
        "home/.local/bin",
        "home/.bun/bin",
        "home/.volta/bin",
        "data/npm",
        "home/scoop/apps/opencode/current",
        "home/.nvm/versions/node/v20.0.0/bin",
        "home/.nvm/versions/node/v9.0.0/bin",
        "local/Programs/Ollama",
        "elsewhere",
    ];
    let mut names: Vec<String> = ["claude", "codex", "kiro-cli", "opencode", "ollama"]
        .map(|name| format!("{name}{exe}"))
        .into();
    names.extend(
        [
            "node_modules/@anthropic-ai/claude-code/bin/claude.exe",
            "node_modules/@anthropic-ai/claude-code/cli.js",
            "node_modules/@openai/codex/bin/codex.js",
            "node_modules/opencode-windows-arm64/bin/opencode.exe",
            "node_modules/opencode-windows-x64/bin/opencode.exe",
            "node_modules/opencode-ai/node_modules/opencode-windows-arm64/bin/opencode.exe",
            "node_modules/opencode-ai/node_modules/opencode-windows-x64/bin/opencode.exe",
        ]
        .map(str::to_owned),
    );
    let program = |path: PathBuf| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        }
    };
    // Computer `n` lacks the first `n` places; and one more for each name, without the ones before.
    let mut computers = Vec::new();
    for at in 0..places.len() {
        let computer = base.join(format!("place-{at}"));
        for place in &places[at..] {
            names
                .iter()
                .for_each(|name| program(computer.join(place).join(name)));
        }
        computers.push(computer);
    }
    for at in 0..names.len() {
        let computer = base.join(format!("name-{at}"));
        names[at..]
            .iter()
            .for_each(|name| program(computer.join("path-2").join(name)));
        computers.push(computer);
    }
    // A folder with the name of a program is not one.
    let computer = base.join("folder");
    std::fs::create_dir_all(computer.join("path-1").join(&names[3])).unwrap();
    computers.push(computer);

    let mut given = Vec::new();
    let mut ours = Vec::new();
    for computer in &computers {
        let paths = [computer.join("path-1"), "".into(), computer.join("path-2")];
        for full in [true, false] {
            let data = |name: &str| full.then(|| computer.join(name));
            let programs = Programs {
                home: computer.join("home"),
                path: std::env::join_paths(&paths).unwrap(),
                app_data: data("data"),
                local_app_data: data("local"),
            };
            let variable = |path: &Option<PathBuf>| json!(path.as_deref().unwrap_or(Path::new("")));
            given.push(json!([programs.home, { "PATH": programs.path.to_str(),
                "APPDATA": variable(&programs.app_data),
                "LOCALAPPDATA": variable(&programs.local_app_data) }]));
            let clis = Cli::ALL.map(|cli| programs.cli(cli));
            let found = clis
                .into_iter()
                .chain([programs.opencode(), programs.ollama()]);
            let found: Vec<Option<PathBuf>> = found.collect();
            ours.push(json!([found, programs.preferred_engine()]));
        }
    }
    let mut asked = case();
    for key in [
        "texts", "problems", "files", "events", "lines", "filled", "rows",
    ] {
        asked[key] = json!([]);
    }
    asked["calls"] = json!([]);
    asked["computers"] = json!(given);
    let expected = reference(&base, &asked);
    // Without the separators each one adds.
    let plain = |found: &Value| found.to_string().replace("\\\\", "/");
    for ((given, ours), theirs) in given
        .iter()
        .zip(&ours)
        .zip(expected["computers"].as_array().unwrap())
    {
        assert_eq!(plain(ours), plain(theirs), "{given}");
    }
    std::fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn a_cli_that_cannot_run_is_not_offered() {
    use std::os::unix::fs::PermissionsExt;
    let home = folder("clis");
    let program = home.join(".local/bin/kiro-cli");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::write(&program, "").unwrap();
    let ours = || Programs::here(&home).cli(Cli::Kiro) == Some(program.clone());
    std::fs::set_permissions(&program, PermissionsExt::from_mode(0o644)).unwrap();
    assert!(!ours());
    std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
    // One in the PATH of whoever runs the tests goes first.
    let elsewhere = Programs::here(Path::new("/synthetic/home"))
        .cli(Cli::Kiro)
        .is_some();
    assert!(ours() || elsewhere);
    std::fs::remove_dir_all(home).unwrap();
}
