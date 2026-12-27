use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::mcp::{turn_off, with_hooks};
use crate::world::{CONFIG, World, mode, until};

/// Processes that are a daemon of this world.
fn daemons(world: &World) -> Vec<i32> {
    let place = format!("XDG_RUNTIME_DIR={}\0", world.dir.join("run").display());
    let processes = fs::read_dir("/proc").unwrap().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok());
    let ours = processes.filter(|pid: &i32| {
        let read = |file: &str| fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
        read("cmdline").ends_with(b"qemu-mcp\0daemon\0") && String::from_utf8_lossy(&read("environ")).contains(&place)
    });
    ours.collect()
}

#[test]
fn many_clients_start_one_daemon() {
    let world = World::new(CONFIG);
    std::thread::scope(|scope| {
        let clients: Vec<_> = (0..8).map(|_| scope.spawn(|| world.run(&["vm", "status"]))).collect();
        for client in clients {
            let status = client.join().unwrap();
            assert_eq!(status.code, 0, "{}", status.err);
            assert!(status.out.contains("test: running"), "{}", status.out);
        }
    });
    until("the others to give up", || daemons(&world).len() == 1);
    assert_eq!(daemons(&world), [world.daemon().unwrap()]);
}

#[test]
fn a_daemon_without_work_ends_and_the_next_call_starts_another() {
    let world = World::new(CONFIG);
    let status = || World::finish(world.command(&["vm", "status"]).env("QEMU_MCP_LINGER", "1"));
    assert_eq!(status().code, 0);
    let first = world.daemon().unwrap();
    until("its end", || daemons(&world).is_empty());
    assert!(!world.runtime().join("daemon.sock").exists());
    assert_eq!(status().code, 0);
    assert_ne!(world.daemon(), Some(first));
}

#[test]
fn what_a_killed_daemon_has_left_is_no_obstacle() {
    let world = World::new(CONFIG);
    let folder = world.runtime();
    fs::create_dir_all(&folder).unwrap();
    // A socket that nobody listens on, state files that make no sense, and one of a VM that
    // is not in the config any more.
    drop(UnixListener::bind(folder.join("daemon.sock")).unwrap());
    fs::write(folder.join("daemon.lock"), "1\n").unwrap();
    fs::write(folder.join("test.json"), "{\"run_id\":").unwrap();
    fs::write(folder.join("gone.json"), json!({ "run_id": "1", "holder": null, "log": null, "usb": [] }).to_string())
        .unwrap();
    let status = world.run(&["vm", "status"]);
    assert_eq!(status.code, 0, "{}", status.err);
    assert!(status.out.contains("test: running"), "{}", status.out);
}

#[test]
fn only_the_user_can_reach_the_daemon() {
    let world = World::new(CONFIG);
    fs::create_dir_all(world.runtime()).unwrap();
    fs::set_permissions(world.runtime(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(world.run(&["vm", "start"]).code, 0);
    assert_eq!(mode(&world.runtime()), 0o700);
    assert_eq!(mode(&world.runtime().join("daemon.sock")), 0o600);
    assert_eq!(mode(&world.runtime().join("test.json")), 0o600);
    let logs = world.dir.join("home/state/qemu-mcp");
    assert_eq!(mode(&logs), 0o700);
}

struct Raw(BufReader<UnixStream>);

impl Raw {
    fn new(world: &World) -> Self {
        let stream = UnixStream::connect(world.runtime().join("daemon.sock")).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        Self(BufReader::new(stream))
    }

    fn send(&mut self, line: impl std::fmt::Display) {
        writeln!(self.0.get_mut(), "{line}").unwrap();
    }

    /// The next message of this type.
    fn receive(&mut self, kind: &str) -> Value {
        loop {
            let mut line = String::new();
            assert!(self.0.read_line(&mut line).unwrap() > 0, "the daemon has hung up");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["type"] == kind {
                return message;
            }
        }
    }
}

#[test]
fn strange_clients_do_not_harm_the_daemon() {
    let world = World::new(CONFIG);
    assert_eq!(world.run(&["vm", "status"]).code, 0);
    let before = world.daemon();
    let session = json!({ "id": "raw", "cwd": "/", "env": {}, "lasting": false });
    let hello = json!({ "type": "hello", "version": "9", "session": session });
    let call = |id: u32| json!({ "type": "call", "id": id, "tool": "vm_status", "args": {} });

    // Says nothing, half a line, or something that is not even text.
    drop(Raw::new(&world));
    write!(Raw::new(&world).0.get_mut(), "{{\"type\":").unwrap();
    Raw::new(&world).0.get_mut().write_all(b"\xff\xfe\n\0\n").unwrap();

    // A greeting from another version is no reason to hang up, but such a client gets nothing done.
    let mut raw = Raw::new(&world);
    raw.send("{\"type\":\"hallo\"}");
    raw.receive("hello");
    raw.send(call(1));
    assert!(raw.receive("done").to_string().contains("has not said who it is"));

    let mut raw = Raw::new(&world);
    raw.send(&hello);
    let greeting = raw.receive("hello");
    assert_eq!((&greeting["version"], &greeting["busy"]), (&json!(env!("CARGO_PKG_VERSION")), &json!(false)));
    assert!(greeting["built"].as_u64().unwrap() > 0);
    raw.send("this is not JSON");
    raw.send(json!({ "type": "answer", "id": 77, "yes": true }));
    raw.send(json!({ "type": "cancel", "id": 78 }));
    raw.send(json!({ "type": "teleport", "id": 5 }));
    let refused = raw.receive("done");
    assert_eq!(refused["id"], 5);
    assert!(refused.to_string().contains("does not understand"), "{refused}");
    raw.send(json!({ "type": "call", "id": 6, "tool": "keyboard", "args": { "text": "x".repeat(8 << 20) } }));
    assert_eq!(raw.receive("begun")["id"], 6);
    assert_eq!(raw.receive("done")["reply"]["failed"], true);
    raw.send(call(7));
    assert!(raw.receive("done").to_string().contains("test: running"));
    assert_eq!(world.daemon(), before);
}

#[test]
fn a_very_large_answer_arrives_complete() {
    let world = World::new(CONFIG);
    fs::create_dir_all(world.runtime()).unwrap();
    let listener = UnixListener::bind(world.runtime().join("daemon.sock")).unwrap();
    let daemon = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut raw = Raw(BufReader::new(stream));
        raw.receive("hello");
        raw.send(json!({ "type": "hello", "version": "99.0.0", "built": 1, "busy": true }));
        let id = raw.receive("call")["id"].clone();
        let blocks = json!([{ "type": "text", "text": "ä".repeat(10 << 20) }]);
        raw.send(json!({ "type": "done", "id": id, "reply": { "blocks": blocks, "failed": false } }));
    });
    let answer = world.run(&["vm", "status"]);
    daemon.join().unwrap();
    assert_eq!((answer.code, answer.out.trim_end().chars().count()), (0, 10 << 20));
}

#[tokio::test]
async fn a_start_goes_on_when_the_daemon_has_to_end() {
    let world = World::new(&with_hooks("echo begin >> WORLD/trace; sleep 1"));
    let mut server = world.server("a").await;
    turn_off(&mut server).await;
    let id = server.ask("tools/call", json!({ "name": "vm_start", "arguments": {} })).await;
    until("the start", || !world.trace().is_empty());
    let before = world.daemon().unwrap();
    world.signal(libc::SIGTERM);
    // A client that comes now waits for the next daemon.
    let status = world.run(&["vm", "status"]);
    assert_eq!(status.code, 0, "{}", status.err);
    assert_ne!(world.daemon(), Some(before));
    // What comes after it is the next daemon, whose test driver knows nothing of this run.
    assert_eq!(world.trace()[..3], ["begin", "before a", "after a"]);
    let answer = server.answer(id).await;
    assert!(answer.to_string().contains("so it was booted"), "{answer}");
}

#[tokio::test]
async fn a_running_vm_goes_on_when_the_daemon_has_to_end() {
    let world = World::new(&with_hooks("true"));
    let mut server = world.server("a").await;
    turn_off(&mut server).await;
    assert!(!server.call("vm_start", json!({})).await.failed);
    world.signal(libc::SIGTERM);
    until("its end", || daemons(&world).is_empty() || world.trace().len() > 2);
    assert_eq!(world.trace(), ["before a", "after a"]);
}

#[tokio::test]
async fn when_the_user_logs_out_the_vm_is_saved() {
    let world = World::new(&with_hooks("true"));
    let mut server = world.server("a").await;
    turn_off(&mut server).await;
    assert!(!server.call("vm_start", json!({})).await.failed);
    world.script("systemctl", "[ \"$*\" = '--user is-system-running' ] && echo stopping");
    let before = world.daemon().unwrap();
    world.signal(libc::SIGTERM);
    until("its end", || !daemons(&world).contains(&before));
    assert_eq!(world.trace(), ["before a", "after a", "saved a"]);
    assert!(!world.runtime().join("test.json").exists());
}

/// systemd knows nothing of the folders and the search path of the calling session.
#[test]
fn a_daemon_of_systemd_finds_the_files_of_its_client() {
    let world = World::new(&with_hooks("my-broker"));
    world.script("my-broker", "true");
    world.script(
        "systemd-run",
        "echo \"$*\" > \"$HOME/asked\"
         for word in \"$@\"; do
           case $word in
             --setenv=*) set -- \"$@\" \"${word#--setenv=}\"; shift ;;
             --*) shift ;;
             *) set -- \"$@\" \"$word\"; shift ;;
           esac
         done
         /usr/bin/env -i HOME=/nowhere \"$@\" > /dev/null 2>&1 &",
    );
    let status = world.run(&["vm", "status"]);
    assert!(status.code == 0 && status.out.contains("test: running"), "{}{}", status.out, status.err);
    let asked = fs::read_to_string(world.dir.join("home/asked")).unwrap();
    assert!(asked.starts_with("--user --collect") && asked.contains("Restart=on-failure"), "{asked}");
    let environment = fs::read_to_string(format!("/proc/{}/environ", world.daemon().unwrap())).unwrap();
    assert!(environment.contains("HOME=/nowhere"), "{environment}");
    assert!(!world.dir.join("home/state/qemu-mcp/daemon.log").exists());
}

#[tokio::test]
async fn a_broken_config_does_not_make_a_running_vm_unreachable() {
    let world = World::new(CONFIG);
    let mut server = world.server("a").await;
    server.call("vm_start", json!({ "purpose": "long work" })).await;
    for broken in ["[vm.test", "[vm.other]"] {
        world.configure(broken);
        let status = server.call("vm_status", json!({})).await;
        assert!(status.text.contains("used by this session") && status.text.contains("long work"), "{}", status.text);
        let picture = server.call("screenshot", json!({ "vm": "test" })).await;
        assert!(!picture.failed, "{}", picture.text);
        // Also for a daemon that has never seen the good one.
        let before = world.daemon().unwrap();
        world.signal(libc::SIGKILL);
        until("the next daemon", || world.daemon().is_some_and(|d| d != before));
        let status = server.call("vm_status", json!({})).await;
        assert!(status.text.contains("used by this session"), "{}", status.text);
        assert_eq!(status.text.contains("The config cannot be used"), broken == "[vm.test", "{}", status.text);
        let status = world.run(&["vm", "status"]);
        assert!(status.out.contains("used by session a"), "{}{}", status.out, status.err);
    }
    let saved = server.call("vm_save", json!({ "vm": "test" })).await;
    assert!(!saved.failed && saved.text.contains("test is free again"), "{}", saved.text);
}

#[tokio::test]
async fn who_waits_learns_that_the_other_session_has_ended() {
    let world = World::new(CONFIG);
    let mut a = world.server("a").await;
    let mut b = world.server("b").await;
    assert!(!a.call("vm_start", json!({ "purpose": "a drawing" })).await.failed);
    for (tool, arguments) in [
        ("vm_start", json!({})),
        ("screenshot", json!({})),
        ("vm_save", json!({})),
        ("vm_power", json!({ "action": "shutdown" })),
        ("keyboard", json!({ "text": "x" })),
    ] {
        let refused = b.call(tool, arguments).await;
        assert!(refused.failed && refused.text.contains("test is in use by session a in "), "{tool}: {}", refused.text);
        assert!(refused.text.contains("a drawing"), "{}", refused.text);
    }
    // A command of the same session is the same holder.
    let mut command = world.command(&["shot", "mine.png"]);
    assert_eq!(World::finish(command.env("CLAUDE_CODE_SESSION_ID", "a")).code, 0);
    a.close().await;
    let begin = Instant::now();
    loop {
        let refused = b.call("vm_start", json!({})).await;
        assert!(refused.failed);
        if refused.text.contains("That session has ended") {
            break;
        }
        assert!(begin.elapsed() < Duration::from_secs(20), "{}", refused.text);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
