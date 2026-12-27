use std::fs;
use std::process::Stdio;

use serde_json::{Value, json};

use crate::world::{CONFIG, World};

/// The commands of `qemu-mcp … --help`, with their own ones.
fn commands(world: &World, path: &[String], found: &mut Vec<Vec<String>>) {
    let mut arguments: Vec<&str> = path.iter().map(String::as_str).collect();
    arguments.push("--help");
    let help = world.run(&arguments);
    assert_eq!((help.code, help.err.as_str()), (0, ""), "{path:?}");
    assert!(help.out.contains("Usage: qemu-mcp"), "{path:?}: {}", help.out);
    let about = help.out.lines().next().unwrap();
    assert!(path.len() < 2 || about.len() > 10, "{path:?} says nothing about itself: {about}");
    found.push(path.to_vec());
    let list = help.out.split("Commands:\n").nth(1).unwrap_or_default();
    for line in list.lines().take_while(|l| l.starts_with("  ")) {
        let Some(name) = line.split_whitespace().next().filter(|n| *n != "help") else { continue };
        let inner: Vec<String> = path.iter().cloned().chain([name.to_owned()]).collect();
        commands(world, &inner, found);
    }
}

#[test]
fn every_command_explains_itself() {
    let world = World::new(CONFIG);
    let mut found = Vec::new();
    commands(&world, &[], &mut found);
    let found: Vec<String> = found.iter().map(|c| c.join(" ")).collect();
    for wanted in ["serve", "setup", "doctor", "vm start", "vm save", "vm status", "shot", "run", "usb attach"] {
        assert!(found.iter().any(|f| f == wanted), "{wanted} is not in {found:?}");
    }
    assert!(!found.iter().any(|f| f == "daemon"), "the daemon is not for people");
    assert!(world.daemon().is_none(), "help needs no daemon");
}

#[test]
fn mistakes_on_the_command_line() {
    let world = World::new(CONFIG);
    for (arguments, words) in [
        (&[][..], "Usage: qemu-mcp"),
        (&["nonsense"], "unrecognized subcommand 'nonsense'"),
        (&["vm"], "Usage: qemu-mcp vm"),
        (&["usb", "attach"], "<DEVICE>"),
        (&["run"], "<COMMAND>"),
        (&["run", "--as", "nobody", "dir"], "invalid value 'nobody'"),
        (&["--frobnicate"], "unexpected argument '--frobnicate'"),
    ] {
        let answer = world.run(arguments);
        assert_eq!((answer.code, answer.out.as_str()), (2, ""), "{arguments:?}");
        assert!(answer.err.contains(words), "{arguments:?}: {}", answer.err);
    }
    for (arguments, words) in [
        (&["call", "vm_status", "{"][..], "the arguments are not JSON"),
        (&["call", "vm_status", "[1]"], "have to be a JSON object"),
        (&["call", "nonsense"], "nonsense"),
        (&["tools", "nonsense"], "there is no tool nonsense"),
        (&["--vm", "other", "vm", "status"], "no VM called \"other\" in the config. There are: test"),
        (&["shot"], "call vm_start first"),
        (&["run", "dir"], "call vm_start first"),
    ] {
        let answer = world.run(arguments);
        assert_eq!((answer.code, answer.out.as_str()), (1, ""), "{arguments:?}: {}", answer.err);
        assert!(answer.err.starts_with("Error: ") && answer.err.contains(words), "{arguments:?}: {}", answer.err);
    }
}

#[test]
fn a_vm_from_the_command_line() {
    let world = World::new(CONFIG);
    let start = world.run(&["vm", "start"]);
    assert_eq!(
        (start.code, start.err.as_str()),
        (0, "[a picture: `qemu-mcp shot FILE` saves one, --json prints it as base64]\n")
    );
    assert!(start.out.contains("test was already running"), "{}", start.out);
    let shot = world.run(&["shot", "picture.png"]);
    assert_eq!((shot.code, shot.err.as_str()), (0, ""));
    assert!(shot.out.contains("Saved as picture.png"), "{}", shot.out);
    assert!(fs::read(world.dir.join("picture.png")).unwrap().starts_with(b"\x89PNG"));
    let shot = world.run(&["shot", "no/such/folder/picture.png"]);
    assert_eq!(shot.code, 1);
    assert!(shot.err.contains("cannot write no/such/folder/picture.png"), "{}", shot.err);
    let status = world.run(&["vm", "status", "--vm", "test"]);
    assert!(status.out.contains("used from a terminal"), "{}", status.out);
    let save = world.run(&["vm", "save"]);
    assert_eq!((save.code, save.err.as_str()), (0, ""));
    assert!(save.out.contains("test is free again"), "{}", save.out);
}

#[test]
fn answers_as_json() {
    let world = World::new(CONFIG);
    let read = |arguments: &[&str]| {
        let answer = world.run(arguments);
        assert_eq!(answer.err, "", "{arguments:?}");
        (answer.code, serde_json::from_str::<Value>(&answer.out).unwrap())
    };
    let (code, status) = read(&["--json", "vm", "status"]);
    assert_eq!((code, &status["failed"]), (0, &json!(false)));
    assert!(status["blocks"][0]["text"].as_str().unwrap().contains("test: running"));
    let (code, refused) = read(&["shot", "--json"]);
    assert_eq!((code, &refused["failed"]), (1, &json!(true)));
    // An error of the client looks the same.
    let (code, refused) = read(&["--json", "call", "vm_status", "{"]);
    assert_eq!((code, &refused["failed"]), (1, &json!(true)));
    let (code, tools) = read(&["tools", "--json", "vm_start"]);
    assert_eq!((code, &tools[0]["name"]), (0, &json!("vm_start")));
    let (code, checked) = read(&["config", "check", "--json"]);
    assert_eq!((code, &checked["vms"]), (0, &json!(["test"])));
}

#[test]
fn plain_text_without_a_terminal() {
    let world = World::new(CONFIG);
    for arguments in
        [&["vm", "start"][..], &["vm", "status"], &["tools"], &["nonsense"], &["--help"], &["shot", "a/b/c"]]
    {
        let answer = World::finish(world.command(arguments).env("TERM", "xterm-256color"));
        assert!(!answer.out.contains('\x1b') && !answer.err.contains('\x1b'), "{arguments:?}");
    }
}

#[test]
fn a_reader_that_goes_away_is_no_error() {
    let world = World::new(CONFIG);
    for arguments in
        [&["tools"][..], &["tools", "--json"], &["completions", "bash"], &["vm", "status"], &["config", "example"]]
    {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut command = world.command(arguments);
        let output = command.stdout(writer).stderr(Stdio::piped()).spawn().unwrap().wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stderr), "", "{arguments:?}");
        assert_eq!(output.status.code(), Some(0), "{arguments:?}");
    }
}

#[test]
fn the_completions_in_the_repository_are_current() {
    let world = World::new(CONFIG);
    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../completions");
    for (shell, file) in [("bash", "qemu-mcp.bash"), ("zsh", "_qemu-mcp"), ("fish", "qemu-mcp.fish")] {
        let now = world.run(&["completions", shell]).out;
        assert!(now == fs::read_to_string(folder.join(file)).unwrap(), "`make completions` writes {file} anew");
    }
}

#[test]
fn the_config_is_checked() {
    let world = World::new("[vm.win11]");
    let good = world.run(&["config", "check"]);
    assert_eq!(good.code, 0, "{}", good.err);
    assert!(good.out.contains("config.toml is valid. VMs: win11"), "{}", good.out);
    let path = world.run(&["config"]).out;
    assert_eq!(path.trim_end(), world.dir.join("config.toml").to_str().unwrap());

    for (config, words) in [
        ("[vm.a]\nosx = 1", &["line 2", "osx", "expected one of"][..]),
        ("[vm.a.lifecycle]\nstop = \"sleep\"", &["line 2", "sleep", "leave-running"]),
        ("[defaults]\nidle_save_minutes = \"15\"", &["line 2", "invalid type: string"]),
        ("[vm.a\n", &["line 1"]),
        ("default_vm = \"b\"\n[vm.a]", &["there is no [vm.b]"]),
        ("[vm.a.usb]\nallow = [\"xyz\"]", &["[vm.a]", "\"xyz\" is not a USB ID"]),
        ("[vm.a]\n[vm.b]\ndomain = \"a\"", &["the same virtual machine"]),
        ("", &["it has no VM"]),
    ] {
        world.configure(config);
        let bad = world.run(&["config", "check"]);
        assert_eq!((bad.code, bad.out.as_str()), (1, ""), "{config}");
        assert!(bad.err.contains("config.toml"), "{}", bad.err);
        for word in words {
            assert!(bad.err.contains(word), "{word} is missing: {}", bad.err);
        }
    }

    fs::remove_file(world.dir.join("config.toml")).unwrap();
    let none = world.run(&["config", "check"]);
    assert!(none.code == 1 && none.err.contains("qemu-mcp config example >"), "{}", none.err);
    let example = world.run(&["config", "example"]).out;
    world.configure(&example);
    assert_eq!(world.run(&["config", "check"]).code, 0);
}

#[tokio::test]
async fn the_user_at_a_terminal_can_take_the_vm_from_a_session() {
    let world = World::new(CONFIG);
    let mut server = world.server("a").await;
    server.call("vm_start", json!({ "purpose": "a drawing" })).await;

    // Without a terminal nobody is asked, and Claude has none.
    let refused = world.run(&["vm", "save"]);
    assert!(refused.code == 1 && refused.err.contains("in use by session a in "), "{}", refused.err);
    assert!(!refused.err.contains("anyway"), "{}", refused.err);
    // A terminal alone is not enough for a session of Claude.
    for (name, value) in [("CLAUDE_CODE_SESSION_ID", "b"), ("CLAUDECODE", "1")] {
        let refused = world.at_terminal(&["vm", "save"], "yes\n", &[(name, value)]);
        assert!(refused.code == 1 && !refused.err.contains("anyway"), "{name}: {}", refused.err);
        assert!(refused.err.contains("in use by session a in "), "{name}: {}", refused.err);
    }
    // Nor is another word than yes.
    let refused = world.at_terminal(&["vm", "save"], "y\n", &[]);
    assert!(refused.err.contains("test is in use by session a in "), "{}", refused.err);
    assert!(refused.err.contains("a drawing. Save it anyway?"), "{}", refused.err);
    assert!(refused.code == 1 && refused.err.contains("qemu-mcp vm save"), "{}", refused.err);
    assert!(!server.call("screenshot", json!({})).await.failed);

    let saved = world.at_terminal(&["vm", "save"], "yes\n", &[]);
    assert_eq!(saved.code, 0, "{}", saved.err);
    assert!(saved.out.contains("test is free again"), "{}", saved.out);
    let told = server.call("screenshot", json!({})).await;
    assert!(told.failed && told.text.contains("The user has taken it over in a terminal"), "{}", told.text);

    // Two questions: one about the session and one about the VM.
    server.call("vm_start", json!({ "purpose": "a drawing" })).await;
    let off = world.at_terminal(&["call", "vm_power", "{\"action\": \"power_off\"}"], "yes\nyes\n", &[]);
    assert_eq!(off.code, 0, "{}", off.err);
    assert!(off.err.contains("Go on anyway?") && off.err.contains("Cut the power"), "{}", off.err);
    assert!(world.run(&["vm", "status"]).out.contains("test: off"));
}

#[tokio::test]
async fn a_purpose_stays_until_another_one_is_given() {
    let world = World::new(CONFIG);
    let mut server = world.server("a").await;
    server.call("vm_start", json!({ "purpose": "a drawing" })).await;
    for (arguments, purpose) in [(&["vm", "start"][..], "a drawing"), (&["vm", "start", "a film"], "a film")] {
        let mut command = world.command(arguments);
        assert_eq!(World::finish(command.env("CLAUDE_CODE_SESSION_ID", "a")).code, 0);
        let status = server.call("vm_status", json!({})).await.text;
        assert!(status.contains(&format!("used by this session for 0 min: {purpose}\n")), "{status}");
    }
}
