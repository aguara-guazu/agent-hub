//! The terminal sessions of the assistants against 1.0.3: the folder, the session and what each
//! turn is given. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{context, in_json, reference};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, stringify};
use hub_memory::assistants::sessions::{
    AssistantSessions, ClaudeSession, OpenTeams, Place, Ports, ReadTools, TeamTurn,
};
use hub_memory::assistants::terminal::{Terminal, TerminalAnswer, TerminalInput};
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{Cancel, Error, Reply};
use serde_json::{Map, Value, json};

#[derive(Default)]
struct World {
    script: Mutex<VecDeque<Value>>,
    calls: Mutex<Vec<Value>>,
}

impl World {
    fn call(&self, name: &str, value: Value) {
        self.calls.lock().unwrap().push(json!([name, value]));
    }
}

impl hub_memory::Switches for World {
    fn enabled(&self, _: ModuleId) -> bool {
        true
    }
    fn collaboration(&self) -> bool {
        true
    }
}

impl hub_memory::Signals for World {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

struct Scripted(Arc<World>);

impl Terminal for Scripted {
    fn run<'a>(&'a self, input: TerminalInput, _: &'a Cancel) -> Reply<'a, TerminalAnswer, Error> {
        Box::pin(async move {
            let next = self.0.script.lock().unwrap().pop_front();
            let next = next.unwrap_or_else(|| json!({}));
            let env: Map<String, Value> = input
                .env
                .iter()
                .map(|(name, value)| (name.clone(), json!(value)))
                .collect();
            self.0.call(
                "terminal",
                json!({
                    "provider": input.provider, "model": input.model, "effort": input.effort,
                    "cwd": input.cwd, "prompt": input.prompt, "session": input.session,
                    "env": env, "readTools": input.read_tools,
                }),
            );
            if let Some(wait) = next["wait"].as_u64() {
                tokio::time::sleep(Duration::from_millis(wait)).await;
            }
            self.0.call("answered", json!({ "prompt": input.prompt }));
            if let Some(message) = next["fail"].as_str() {
                let status = next["status"].as_u64().unwrap_or(502) as u16;
                let refusal = match next["code"].as_str() {
                    Some(code) => ContractError::coded(status, message.to_owned(), code),
                    None => ContractError::new(status, message.to_owned()),
                };
                return Err(refusal.into());
            }
            let value = next.get("value").cloned().unwrap_or_else(|| json!({}));
            Ok(TerminalAnswer {
                value: JsValue::from(&value),
                session: next["session"].as_str().map(str::to_owned),
                input_tokens: 3.0,
                output_tokens: 4.0,
            })
        })
    }
}

struct Teams(Arc<World>);

struct Grant(Arc<World>, String);

impl Drop for Grant {
    fn drop(&mut self) {
        self.0.call("closed", json!({ "project": self.1 }));
    }
}

impl OpenTeams for Teams {
    fn open<'a>(
        &'a self,
        project: &'a str,
        cwd: &'a Path,
        _: &'a Cancel,
    ) -> Reply<'a, Option<TeamTurn>, Error> {
        Box::pin(async move {
            self.0
                .call("open", json!({ "project": project, "cwd": cwd }));
            Ok((!project.starts_with('2')).then(|| TeamTurn {
                env: vec![("TEAM".to_owned(), "1".to_owned())],
                guidance: "Equipo disponible.".to_owned(),
                grant: Box::new(Grant(self.0.clone(), project.to_owned())),
            }))
        })
    }
}

impl ReadTools for World {
    fn of(&self, provider: &str) -> Vec<String> {
        vec![format!("{provider}_search")]
    }
}

impl ClaudeSession for World {
    fn required(&self) {
        self.call("claude", json!("required"));
    }

    fn working(&self) -> Reply<'_, (), Error> {
        Box::pin(async {
            self.call("claude", json!("working"));
            Ok(())
        })
    }
}

const PROJECT: &str = "11111111-1111-4111-8111-111111111111";
const WITHOUT_TEAMS: &str = "22222222-2222-4222-8222-222222222222";

fn steps(work: &Path) -> Vec<Value> {
    let folder = |name: &str| {
        let path = work.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path.to_string_lossy().into_owned()
    };
    let (first, second, third) = (folder("a-first"), folder("b-second"), folder("c-third"));
    let file = work.join("a-file");
    std::fs::write(&file, "x").unwrap();
    let file = file.to_string_lossy().into_owned();
    let data = json!({ "folders": ["relative/path", work.join("missing"), file, second, 7] });
    let sql = |query: String| json!({ "sql": query });
    let project = |id: &str, data: &Value| {
        sql(format!(
            "INSERT INTO entities(id,kind,title,data) VALUES('{id}','project','P','{data}')"
        ))
    };
    let mut steps = vec![project(PROJECT, &data), project(WITHOUT_TEAMS, &json!({}))];
    for (id, path) in [("r1", &third), ("r2", &first)] {
        steps.push(sql(format!(
            "INSERT INTO project_repositories(id,project_id,canonical_remote_url,repo_path,default_branch,allowed_branches,created_at) VALUES('{id}','{PROJECT}','{id}','{path}','main','[]','2026-09-06T15:00:00.000Z')"
        )));
    }

    let input = |provider: &str, model: &str, effort: &str| json!({ "provider": provider, "model": model, "effort": effort, "prompt": "Pregunta" });
    let claude = input("claude_code", "m1", "high");
    let turn = |changes: Value, script: Value| {
        let mut turn = json!({ "project": PROJECT, "repository": "", "conversation": "case/a", "input": claude });
        for (name, value) in changes.as_object().unwrap() {
            turn[name] = value.clone();
        }
        json!({ "turn": turn, "script": script })
    };
    let dump = json!({ "dump": "SELECT * FROM assistant_terminal_sessions ORDER BY project_id,conversation" });
    let ok = |session: &str| json!([{ "session": session, "value": { "reply": "sí" } }]);
    let missing = json!({ "fail": "No está", "code": "assistant_session_missing", "status": 404 });

    steps.push(turn(json!({}), ok("s1")));
    steps.push(turn(json!({}), ok("s2")));
    steps.push(dump.clone());
    // Another model, effort, provider or folder does not continue the session.
    steps.push(turn(
        json!({ "input": input("claude_code", "m2", "high") }),
        ok("s3"),
    ));
    steps.push(turn(
        json!({ "input": input("claude_code", "m2", "low") }),
        ok("s4"),
    ));
    steps.push(turn(
        json!({ "input": input("codex_cli", "m2", "low") }),
        ok("s5"),
    ));
    steps.push(turn(
        json!({ "input": input("codex_cli", "m2", "low"), "repository": third }),
        ok("s6"),
    ));
    steps.push(turn(
        json!({ "input": input("codex_cli", "m2", "low"), "repository": third }),
        json!([{}]),
    ));
    steps.push(turn(
        json!({ "input": input("codex_cli", "m2", "low"), "repository": third }),
        json!([missing, { "session": "s7" }]),
    ));
    steps.push(turn(
        json!({ "input": input("codex_cli", "m2", "low"), "repository": third }),
        json!([{ "fail": "Falló" }]),
    ));
    steps.push(turn(
        json!({ "conversation": "case/new" }),
        json!([missing]),
    ));
    steps.push(dump.clone());
    steps.push(turn(json!({ "conversation": null }), ok("s8")));
    steps.push(turn(
        json!({ "conversation": "portfolio", "team": false }),
        ok("s9"),
    ));
    steps.push(turn(
        json!({ "conversation": "task", "team": false, "worktree": second }),
        ok("s10"),
    ));
    steps.push(turn(
        json!({ "project": WITHOUT_TEAMS, "conversation": "plain" }),
        ok("s11"),
    ));
    steps.push(turn(
        json!({ "conversation": "kiro", "input": input("kiro", "m", "") }),
        ok("s12"),
    ));
    steps.push(turn(
        json!({ "input": claude }),
        json!([{ "fail": "Venció", "code": "login_required", "status": 409 }]),
    ));
    steps.push(turn(
        json!({ "input": input("codex_cli", "m", "") }),
        json!([{ "fail": "Venció", "code": "login_required", "status": 409 }]),
    ));
    let queued = |prompt: &str| {
        let mut asked = input("codex_cli", "m9", "");
        asked["prompt"] = json!(prompt);
        json!({ "project": PROJECT, "repository": "", "conversation": "queue", "team": false, "input": asked })
    };
    steps.push(json!({ "together": [queued("uno"), queued("dos")], "script": [{ "wait": 200, "session": "q1" }, { "session": "q2" }] }));
    steps.push(dump);
    steps
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let context = context(memory, world.clone(), world.clone());
    let key = json!({ "api_key": "synthetic-key" });
    context
        .vault
        .save("kiro", &hub_store::Secret::new(JsValue::from(&key)))
        .unwrap();
    let store = Store::new(context);
    let ports = Ports {
        teams: Some(Arc::new(Teams(world.clone()))),
        read_tools: Some(world.clone()),
        claude: Some(world.clone()),
    };
    let sessions = AssistantSessions::new(store.clone(), Arc::new(Scripted(world.clone())), ports);
    let turn = async |asked: &Value| {
        let text = |name: &str| asked[name].as_str();
        let input = |name: &str| asked["input"][name].as_str().unwrap().to_owned();
        let place = Place {
            project: text("project").unwrap(),
            repository: text("repository").unwrap(),
            conversation: text("conversation"),
            team: asked["team"] != false,
            worktree: text("worktree").map(Path::new),
        };
        let given = TerminalInput {
            provider: input("provider"),
            model: input("model"),
            effort: input("effort"),
            cwd: Default::default(),
            prompt: input("prompt"),
            schema: JsValue::Null,
            accepts: Arc::new(|_| true),
            session: None,
            env: Vec::new(),
            read_tools: Vec::new(),
        };
        match sessions.run(place, given, &Cancel::never()).await {
            Ok(answer) => {
                json!({ "session": answer.session, "value": answer.value.to_serde() })
            }
            Err(error) => json!({ "error": error.to_string() }),
        }
    };
    let mut lines = Vec::new();
    for step in steps {
        if let Some(query) = step["sql"].as_str() {
            let query = query.to_owned();
            write(&store.context.db, move |sql| {
                Ok(sql.query(&query, &[]).map(drop)?)
            })
            .await
            .unwrap();
            continue;
        }
        *world.script.lock().unwrap() = step["script"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into();
        world.calls.lock().unwrap().clear();
        let answer = if let Some(query) = step["dump"].as_str() {
            let query = query.to_owned();
            let rows = write(&store.context.db, move |sql| {
                jsons(&sql.query(&query, &[])?)
            });
            rows.await.unwrap().to_serde()
        } else if step["together"].is_array() {
            let later = async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                turn(&step["together"][1]).await
            };
            let (first, second) = tokio::join!(turn(&step["together"][0]), later);
            json!([first, second])
        } else {
            turn(&step["turn"]).await
        };
        let calls = world.calls.lock().unwrap().clone();
        lines.push(json!({ "answer": answer, "calls": calls }).to_string());
    }
    lines
}

#[tokio::test(flavor = "multi_thread")]
async fn turns_match() {
    let folder = std::env::temp_dir().join(format!("hub-sessions-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    let work = folder.join("work");
    for path in [&mine, &theirs, &work] {
        std::fs::create_dir_all(path).unwrap();
    }
    let work = hub_js::path::realpath_promises(&work).unwrap();
    let file = folder.join("steps.json");
    let steps = steps(&work);
    std::fs::write(&file, serde_json::to_vec(&steps).unwrap()).unwrap();
    let output = reference("assistant-sessions-reference.mjs", &[&theirs, &file]);
    let ours = ours(&mine, &steps).await;
    // Each side has its own memory folder.
    let plain = |line: &str, memory: &Path| {
        let real = hub_js::path::realpath_promises(memory).unwrap();
        let line = line.replace(&in_json(&real), "<memory>");
        stringify(&parse(&line).unwrap())
    };
    let expected: Vec<String> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| plain(line, &theirs))
        .collect();
    let ours: Vec<String> = ours.iter().map(|line| plain(line, &mine)).collect();
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        let sorted = |line: &str| serde_json::from_str::<Value>(line).unwrap();
        assert_eq!(sorted(ours), sorted(expected), "line {at}");
    }
    assert_eq!(ours.len(), expected.len());
    assert!(ours[1].contains(r#""session":"s1""#) && ours[1].contains("a-first"));
}
