use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};

use crate::world::{CONFIG, Server, World, until};

fn yes() -> Value {
    json!({ "action": "accept", "content": { "agree": true } })
}

/// With hooks that write down when they run and for whom.
pub fn with_hooks(before_start: &str) -> String {
    let line = |name: &str| format!("echo {name} $CLAUDE_CODE_SESSION_ID >> WORLD/trace");
    format!(
        "{CONFIG}
        [hooks]
        before_start = \"{before_start}; {}\"
        after_start = \"{}\"
        after_save = \"{}\"
        ",
        line("before"),
        line("after"),
        line("saved")
    )
}

/// The domain is on in the beginning. With the user's yes it can be turned off, and from
/// then on it is a VM like any other.
pub async fn turn_off(server: &mut Server) {
    assert!(!server.call("vm_start", json!({ "purpose": "a test" })).await.failed);
    server.answers.push_back(yes());
    let off = server.call("vm_power", json!({ "action": "power_off" })).await;
    assert!(!off.failed, "{}", off.text);
}

#[tokio::test]
async fn every_client_gets_a_version_it_knows() {
    let world = World::new(CONFIG);
    for (asked, answered) in [
        ("2024-11-05", "2024-11-05"),
        ("2025-03-26", "2025-03-26"),
        ("2025-06-18", "2025-06-18"),
        ("2025-11-25", "2025-11-25"),
        // Unknown ones, and one that no longer greets like this.
        ("2026-07-28", "2025-11-25"),
        ("2030-01-01", "2025-11-25"),
        ("nonsense", "2025-11-25"),
    ] {
        let mut server = world.silent_server("a");
        let hello = server.initialize(asked, json!({})).await;
        let hello = &hello["result"];
        assert_eq!(hello["protocolVersion"], answered, "for {asked}");
        assert_eq!(hello["serverInfo"]["name"], "qemu-mcp");
        assert_eq!(hello["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(hello["capabilities"]["tools"].is_object());
        let instructions = hello["instructions"].as_str().unwrap();
        assert!(instructions.len() > 1000 && instructions.len() <= 4096, "{} bytes", instructions.len());
        assert_eq!(server.close().await, 0);
    }
    assert!(world.daemon().is_none(), "a session that calls no tool needs no daemon");
}

#[tokio::test]
async fn a_client_without_a_greeting() {
    let world = World::new(CONFIG);
    let mut server = world.silent_server("a");
    server.meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
        "io.modelcontextprotocol/clientCapabilities": { "elicitation": {} },
    });
    let found = server.request("server/discover", json!({})).await;
    let versions = found["result"]["supportedVersions"].as_array().unwrap();
    assert!(versions.contains(&json!("2026-07-28")), "{found}");
    assert!(found["result"]["instructions"].is_string());
    let list = server.request("tools/list", json!({})).await;
    assert!(list["result"]["tools"].as_array().unwrap().len() > 20);
    assert!(!server.call("vm_start", json!({})).await.failed);

    // The question comes as a result, and the answer with the next request.
    let call = json!({ "name": "vm_power", "arguments": { "action": "power_off" } });
    for (answer, agreed) in [
        (json!({ "action": "accept", "content": { "agree": false } }), false),
        (json!({ "action": "cancel" }), false),
        (Value::Null, false),
        (yes(), true),
    ] {
        let question = server.request("tools/call", call.clone()).await;
        let question = &question["result"];
        assert_eq!(question["resultType"], "input_required", "{question}");
        let form = &question["inputRequests"]["confirm"];
        assert_eq!(form["method"], "elicitation/create", "{question}");
        assert!(form["params"]["message"].as_str().unwrap().contains("Cut the power"));
        assert_eq!(form["params"]["requestedSchema"]["required"], json!(["agree"]));
        let mut again = call.clone();
        again["requestState"] = question["requestState"].clone();
        again["inputResponses"] = json!({ "confirm": answer });
        let done = Server::read(&server.request("tools/call", again).await);
        assert_eq!(done.failed, !agreed, "{answer}: {}", done.text);
        assert_eq!(done.text.contains("the user has not agreed"), !agreed);
    }
    assert!(server.questions.is_empty());
    assert_eq!(server.close().await, 0);
}

/// What the API of Claude accepts as the schema of a tool, and what Claude Code cuts off.
#[tokio::test]
async fn the_tools_fit_the_limits_of_claude() {
    let world = World::new(CONFIG);
    let mut server = world.server("a").await;
    let list = server.request("tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let mut names = std::collections::BTreeSet::new();
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(names.insert(name), "{name} is there twice");
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && name.len() <= 40, "{name}");
        let text = tool["description"].as_str().unwrap();
        assert!(text.len() > 20 && text.len() <= 16384, "{name}: {} bytes", text.len());
        assert!(!tool["title"].as_str().unwrap().is_empty(), "{name}");
        let hints = &tool["annotations"];
        assert!(hints["readOnlyHint"].is_boolean() && hints["destructiveHint"].is_boolean(), "{name}: {hints}");
        assert!(!(hints["readOnlyHint"] == true && hints["destructiveHint"] == true), "{name}: {hints}");
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{name}");
        for word in ["oneOf", "anyOf", "allOf"] {
            assert!(schema.get(word).is_none(), "{name}: {word} at the top");
        }
        check_schema(name, schema);
    }
    assert!(!names.contains("setup"), "setup is for the terminal");
    for (tool, word) in [("vm_status", "readOnlyHint"), ("vm_power", "destructiveHint")] {
        let tool = tools.iter().find(|t| t["name"] == tool).unwrap();
        assert_eq!(tool["annotations"][word], true, "{tool}");
    }
    assert_eq!(server.close().await, 0);
}

fn check_schema(at: &str, schema: &Value) {
    let Some(schema) = schema.as_object() else {
        assert!(schema.is_boolean(), "{at}: {schema}");
        return;
    };
    let kinds: Vec<&str> = match schema.get("type") {
        Some(Value::String(kind)) => vec![kind],
        Some(Value::Array(kinds)) => kinds.iter().map(|k| k.as_str().unwrap()).collect(),
        None => Vec::new(),
        Some(other) => panic!("{at}: type {other}"),
    };
    for kind in kinds {
        let known = ["object", "array", "string", "integer", "number", "boolean", "null"];
        assert!(known.contains(&kind), "{at}: type {kind}");
    }
    for (word, value) in schema {
        match word.as_str() {
            "properties" => {
                for (name, inner) in value.as_object().unwrap() {
                    assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'), "{at}.{name}");
                    check_schema(&format!("{at}.{name}"), inner);
                }
            }
            "required" => {
                for name in value.as_array().unwrap() {
                    assert!(schema["properties"].get(name.as_str().unwrap()).is_some(), "{at}: requires {name}");
                }
            }
            "items" | "additionalProperties" => check_schema(&format!("{at}[]"), value),
            "anyOf" | "oneOf" => value.as_array().unwrap().iter().for_each(|inner| check_schema(at, inner)),
            "enum" => assert!(!value.as_array().unwrap().is_empty(), "{at}"),
            "type" | "description" | "default" | "const" | "format" | "minimum" | "maximum" | "minItems"
            | "maxItems" => {}
            other => panic!("{at}: unexpected {other}"),
        }
    }
}

#[tokio::test]
async fn wrong_calls_are_answered() {
    let world = World::new(CONFIG);
    let mut server = world.server("a").await;
    for (tool, arguments, words) in [
        ("vm_status", json!({ "vm": 5 }), "expected a string"),
        ("vm_status", json!({ "nonsense": 5 }), "unknown field `nonsense`, expected `vm`"),
        ("vm_status", json!({ "vm": "other" }), "There are: test"),
        ("vm_power", json!({}), "missing field `action`"),
        ("vm_power", json!({ "action": "explode" }), "explode"),
        ("screenshot", json!({}), "call vm_start first"),
    ] {
        let answer = server.call(tool, arguments).await;
        assert!(answer.failed && answer.text.contains(words), "{tool}: {}", answer.text);
    }
    for tool in ["nonsense", "setup"] {
        let answer = server.request("tools/call", json!({ "name": tool, "arguments": {} })).await;
        assert_eq!(answer["error"]["code"], -32602, "{answer}");
        assert!(answer["error"]["message"].as_str().unwrap().contains(tool));
    }
    let answer = server.request("nonsense/list", json!({})).await;
    assert_eq!(answer["error"]["code"], -32601, "{answer}");
    // Without arguments at all
    let answer = server.request("tools/call", json!({ "name": "vm_status" })).await;
    assert!(Server::read(&answer).text.contains("test: running"));
    assert_eq!(server.close().await, 0);
}

#[tokio::test]
async fn a_session_starts_uses_and_saves_the_vm() {
    let world = World::new(&with_hooks("true"));
    let mut server = world.server("a").await;

    // Started by somebody else, so nothing here saves it, and turning it off needs a yes.
    let start = server.call("vm_start", json!({ "purpose": "a test" })).await;
    assert!(start.text.contains("somebody else started it"), "{}", start.text);
    let no = json!({ "action": "accept", "content": { "agree": false } });
    for answer in [no.clone(), json!({ "action": "decline" }), json!({ "action": "cancel" })] {
        server.answers.push_back(answer);
        let refused = server.call("vm_power", json!({ "action": "power_off" })).await;
        assert!(refused.failed && refused.text.contains("the user has not agreed"), "{}", refused.text);
    }
    assert!(server.questions[0].contains("Cut the power of the virtual machine test?"));
    turn_off(&mut server).await;
    assert!(world.trace().is_empty(), "no hook runs for a VM of somebody else");

    let start = server.call("vm_start", json!({ "purpose": "a test" })).await;
    assert!(start.text.contains("test had no saved state, so it was booted"), "{}", start.text);
    assert_eq!(world.trace(), ["before a", "after a"]);
    let picture = base64::engine::general_purpose::STANDARD.decode(&start.images[0]).unwrap();
    assert!(picture.starts_with(b"\x89PNG"));
    let status = server.call("vm_status", json!({})).await;
    assert!(status.text.contains("used by this session for 0 min: a test"), "{}", status.text);

    let saved = server.call("vm_save", json!({})).await;
    assert!(!saved.failed && saved.text.contains("test was saved in"), "{}", saved.text);
    assert_eq!(world.trace(), ["before a", "after a", "saved a"]);
    let start = server.call("vm_start", json!({})).await;
    assert!(start.text.contains("test continues from its saved state"), "{}", start.text);

    // Only the user can throw a saved state away.
    assert!(!server.call("vm_save", json!({})).await.failed);
    for (answer, state) in [(no, "with a saved state"), (yes(), "without a saved state")] {
        server.answers.push_back(answer);
        server.call("vm_power", json!({ "action": "discard_saved_state" })).await;
        let status = server.call("vm_status", json!({})).await;
        assert!(status.text.contains(&format!("test: off, {state}")), "{}", status.text);
    }
    assert!(server.questions.last().unwrap().contains("Delete the saved state of the virtual machine test?"));
    let log = std::fs::read_dir(world.dir.join("home/state/qemu-mcp/runs/test")).unwrap().count();
    assert!(log >= 2, "{log} logs");
    assert_eq!(server.close().await, 0);
}

#[tokio::test]
async fn starts_that_are_refused() {
    // A new config means a new connection, and the test driver forgets everything with the
    // last one. So a second section keeps one open.
    let configure = |config: String| {
        let keeper = "[vm.keeper]\nuri = \"test:///default\"\ndomain = \"none\"\nos = \"other\"";
        format!("default_vm = \"test\"\n{keeper}\n{config}")
    };
    let world = World::new(&configure(CONFIG.into()));
    let mut server = world.server("a").await;
    turn_off(&mut server).await;
    assert!(server.call("vm_status", json!({})).await.text.contains("no VM \"none\""));
    for (config, words) in [
        (
            CONFIG.replace("min_free_ram_gb = 0", "min_free_ram_gb = 100000"),
            "not enough RAM: test needs 8.0 GB, 97.7 TB",
        ),
        (
            format!("{CONFIG}lifecycle = {{ no_saved_state = \"refuse\" }}"),
            "test has no saved state, and the config refuses",
        ),
        (
            with_hooks("printf 'RAM BUSY\\\\n1. Do this.\\\\n'; exit 3"),
            "test was not started: RAM BUSY\n1. Do this.\nNext",
        ),
    ] {
        world.configure(&configure(config));
        let refused = server.call("vm_start", json!({})).await;
        assert!(refused.failed && refused.text.contains(words), "{}", refused.text);
        let status = server.call("vm_status", json!({})).await;
        assert!(status.text.contains("test: off") && status.text.contains("free"), "{}", status.text);
    }
    assert!(world.trace().is_empty(), "{:?}", world.trace());
    world.configure(&configure(CONFIG.into()));
    let start = server.call("vm_start", json!({})).await;
    assert!(start.text.contains("so it was booted"), "{}", start.text);
}

#[tokio::test]
async fn of_two_sessions_that_start_at_once_one_gets_the_vm() {
    let world = World::new(CONFIG);
    let (mut a, mut b) = (world.server("a").await, world.server("b").await);
    let (one, two) = tokio::join!(a.call("vm_start", json!({})), b.call("vm_start", json!({})));
    assert!(one.failed != two.failed, "{}\n{}", one.text, two.text);
    let refused = if one.failed { &one } else { &two };
    let holder = if one.failed { "b" } else { "a" };
    assert!(refused.text.contains(&format!("in use by session {holder} in ")), "{}", refused.text);
}

#[tokio::test]
async fn clients_that_cannot_ask_the_user() {
    let world = World::new(CONFIG);
    let mut server = world.silent_server("a");
    server.initialize("2025-11-25", json!({})).await;
    server.call("vm_start", json!({})).await;
    let refused = server.call("vm_power", json!({ "action": "power_off" })).await;
    assert!(refused.failed && refused.text.contains("in a terminal with `qemu-mcp call`"), "{}", refused.text);
    assert!(server.questions.is_empty());
    assert!(server.call("vm_status", json!({})).await.text.contains("test: running"));
}

#[tokio::test]
async fn a_long_call_reports_its_progress() {
    let world = World::new(&with_hooks("sleep 1"));
    let mut server = world.server("a").await;
    turn_off(&mut server).await;
    server.notes.clear();
    let call = json!({ "name": "vm_start", "arguments": {}, "_meta": { "progressToken": "p-1" } });
    let answer = server.request("tools/call", call).await;
    assert!(!Server::read(&answer).failed);
    let mut last = 0.0;
    for note in &server.notes {
        assert_eq!(note["method"], "notifications/progress");
        assert_eq!(note["params"]["progressToken"], "p-1");
        assert!(!note["params"]["message"].as_str().unwrap().is_empty());
        let now = note["params"]["progress"].as_f64().unwrap();
        assert!(now > last, "{note}");
        last = now;
    }
    assert!(server.notes.len() >= 2, "{:?}", server.notes);
}

#[tokio::test]
async fn a_cancelled_call_ends() {
    let world = World::new(CONFIG);
    let mut server = world.server("a").await;
    server.call("vm_start", json!({})).await;
    let endless = json!({ "name": "wait_for", "arguments": { "screen_still": 1_000_000, "timeout_s": 1000 } });
    let id = server.ask("tools/call", endless.clone()).await;
    // Others can be made beside it.
    let begin = Instant::now();
    let status = server.ask("tools/call", json!({ "name": "vm_status" })).await;
    assert!(Server::read(&server.answer(status).await).text.contains("test: running"));
    server.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id } })).await;
    // It gets no answer, so the next one belongs to the next call.
    assert!(!server.call("vm_save", json!({})).await.failed);
    assert!(begin.elapsed() < Duration::from_secs(20));
    assert_eq!(server.close().await, 0);
}

#[tokio::test]
async fn a_question_ends_with_its_call() {
    let world = World::new(CONFIG);
    let mut server = world.server("a").await;
    server.call("vm_start", json!({})).await;
    let id = server.ask("tools/call", json!({ "name": "vm_power", "arguments": { "action": "power_off" } })).await;
    let question = server.receive().await.unwrap();
    assert_eq!(question["method"], "elicitation/create");
    // While the user thinks, the daemon goes away.
    world.signal(libc::SIGKILL);
    let answer = Server::read(&server.answer(id).await);
    assert!(answer.failed && answer.text.contains("the daemon ended during this call"), "{}", answer.text);
    // A late yes is no yes to anything.
    server.send(json!({ "jsonrpc": "2.0", "id": question["id"], "result": yes() })).await;
    let status = server.call("vm_status", json!({})).await;
    assert!(status.text.contains("test: running"), "{}", status.text);
}

#[tokio::test]
async fn the_server_ends_with_its_client_but_a_start_goes_on() {
    let world = World::new(&with_hooks("sleep 1"));
    let mut server = world.server("a").await;
    turn_off(&mut server).await;
    server.ask("tools/call", json!({ "name": "vm_start", "arguments": { "purpose": "a long start" } })).await;
    // It has reached the daemon.
    until("the start", || world.run(&["vm", "status"]).out.contains("a long start"));
    let begin = Instant::now();
    assert_eq!(server.close().await, 0);
    assert!(begin.elapsed() < Duration::from_secs(10), "{:?}", begin.elapsed());
    until("the VM", || world.run(&["vm", "status"]).out.contains("test: running"));
}

#[tokio::test]
async fn a_server_goes_on_after_the_daemon_has_died() {
    let world = World::new(CONFIG);
    let mut server = world.server("a").await;
    server.call("vm_start", json!({ "purpose": "long work" })).await;
    let endless = json!({ "name": "wait_for", "arguments": { "screen_still": 1_000_000, "timeout_s": 1000 } });
    let id = server.ask("tools/call", endless).await;
    let status = server.ask("tools/call", json!({ "name": "vm_status" })).await;
    server.answer(status).await;
    let before = world.daemon().unwrap();
    world.signal(libc::SIGKILL);
    let answer = Server::read(&server.answer(id).await);
    assert!(answer.failed && answer.text.contains("call vm_status"), "{}", answer.text);
    // It connects again although nobody calls a tool, so that the session does not count as
    // ended, and the next daemon knows who has the VM.
    until("the next daemon", || world.daemon().is_some_and(|d| d != before));
    let status = world.run(&["vm", "status"]);
    assert!(status.out.contains("used by session a") && status.out.contains("long work"), "{}", status.out);
    assert!(!server.call("screenshot", json!({})).await.failed);
}

/// Plays a daemon of another version, and says what the client wanted.
fn other_daemon(world: &World, version: &'static str, busy: bool) -> std::thread::JoinHandle<Vec<Value>> {
    std::fs::create_dir_all(world.runtime()).unwrap();
    let path = world.runtime().join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
        let mut seen = vec![serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap()];
        writeln!(stream, "{}", json!({ "type": "hello", "version": version, "busy": busy })).unwrap();
        for line in lines {
            let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
            seen.push(message.clone());
            if message["type"] == "quit" {
                break;
            }
            let blocks = json!([{ "type": "text", "text": "what is that?" }]);
            let reply = json!({ "blocks": blocks, "failed": true });
            writeln!(stream, "{}", json!({ "type": "done", "id": message["id"], "reply": reply })).unwrap();
        }
        let _ = std::fs::remove_file(path);
        seen
    })
}

#[tokio::test]
async fn an_older_daemon_is_replaced_when_it_is_idle() {
    let world = World::new(CONFIG);
    let other = other_daemon(&world, "0.0.1", false);
    let mut server = world.server("a").await;
    let status = server.call("vm_status", json!({})).await;
    assert!(!status.failed && status.text.contains("test: running"), "{}", status.text);
    let seen = other.join().unwrap();
    assert_eq!(seen[0]["session"]["id"], "a");
    assert_eq!(seen[1]["type"], "quit", "{seen:?}");
}

#[tokio::test]
async fn an_older_daemon_with_a_vm_goes_on() {
    let world = World::new(CONFIG);
    let other = other_daemon(&world, "0.0.1", true);
    let mut server = world.server("a").await;
    let status = server.call("vm_status", json!({})).await;
    assert!(status.failed && status.text.contains("what is that?"), "{}", status.text);
    assert!(status.text.contains("a daemon of an earlier build (0.0.1)"), "{}", status.text);
    assert_eq!(server.close().await, 0);
    assert_eq!(other.join().unwrap()[1]["type"], "call");
}

#[tokio::test]
async fn a_newer_daemon_is_not_replaced() {
    let world = World::new(CONFIG);
    let other = other_daemon(&world, "99.0.0", false);
    let mut server = world.server("a").await;
    let status = server.call("vm_status", json!({})).await;
    assert_eq!(status.text, "what is that?");
    assert_eq!(server.close().await, 0);
    assert_eq!(other.join().unwrap()[1]["type"], "call");
}
