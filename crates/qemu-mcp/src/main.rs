mod serve;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use qemu_mcp_core::config::Config;
use qemu_mcp_core::ipc::{Client, Session, Step};
use qemu_mcp_core::reply::{Block, Reply};
use qemu_mcp_core::{daemon, tools};
use serde_json::{Value, json};

/// Virtual machines that Claude starts and uses by itself.
#[derive(Parser)]
#[command(name = "qemu-mcp", version, arg_required_else_help = true)]
struct Cli {
    /// VM from the config, if there are several
    #[arg(long, global = true, value_name = "NAME")]
    vm: Option<String>,
    /// Print the answer as JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// MCP server on standard input and output. Claude Code starts this
    Serve,
    /// Install drivers, guest agent and helper in a Windows guest
    Setup {
        #[arg(value_name = "VM")]
        name: Option<String>,
    },
    /// Check config, VM and guest, and name what is missing
    Doctor {
        #[arg(value_name = "VM")]
        name: Option<String>,
    },
    /// Start, save and inspect the VM
    #[command(subcommand)]
    Vm(VmCommand),
    /// Save a screenshot as a file
    Shot {
        /// File to write
        #[arg(default_value = "screenshot.png")]
        output: PathBuf,
    },
    /// Run a command in the guest
    Run(RunArgs),
    /// List, attach and detach USB devices
    #[command(subcommand)]
    Usb(UsbCommand),
    /// Record USB, network, files and registry, or the screen
    #[command(subcommand)]
    Capture(CaptureCommand),
    /// Call any tool with its arguments as JSON
    Call {
        tool: String,
        /// For example '{"window": "Notepad"}'
        #[arg(default_value = "{}")]
        arguments: String,
    },
    /// List the tools
    Tools {
        /// With the arguments of this tool
        tool: Option<String>,
    },
    /// Show where the config is, print an example, or check it
    Config {
        #[arg(value_enum, default_value_t = ConfigAction::Path)]
        action: ConfigAction,
    },
    /// Print the completions for a shell
    Completions { shell: Shell },
    #[command(hide = true)]
    Daemon,
}

#[derive(Subcommand)]
enum VmCommand {
    /// Start the VM from its saved state and wait until it can be used
    Start {
        /// What for, shown to others who want to use the VM
        #[arg(default_value = "used from a terminal")]
        purpose: String,
    },
    /// Take USB devices back, save the VM and turn it off
    Save,
    /// Who uses the VM and what runs in it
    Status,
}

#[derive(Args)]
struct RunArgs {
    /// Whose rights the command gets
    #[arg(long = "as", value_enum, default_value_t = RunAs::Admin)]
    run_as: RunAs,
    #[arg(long, value_enum)]
    shell: Option<GuestShell>,
    /// Folder in the guest
    #[arg(long)]
    cwd: Option<String>,
    /// Seconds until the command continues in the background
    #[arg(long, default_value_t = 120)]
    timeout: u64,
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum RunAs {
    User,
    Admin,
    System,
}

#[derive(Clone, Copy, ValueEnum)]
enum GuestShell {
    Powershell,
    Cmd,
    Sh,
}

#[derive(Subcommand)]
enum UsbCommand {
    /// Devices of this computer and which of them the config allows
    List,
    /// Hand a device to the VM
    Attach {
        /// vendor:product, part of the name, or port
        device: String,
    },
    /// Take a device back, or all of them
    Detach { device: Option<String> },
}

#[derive(Subcommand)]
enum CaptureCommand {
    Start {
        #[arg(value_enum)]
        kind: CaptureKind,
        /// Name of the files
        #[arg(long)]
        name: Option<String>,
        /// Folder for the files
        #[arg(long)]
        folder: Option<String>,
    },
    /// Write a label into the running captures
    Mark {
        label: String,
    },
    /// End one capture, or all of them, and copy the files
    Stop {
        name: Option<String>,
    },
    List,
}

#[derive(Clone, Copy, ValueEnum)]
enum CaptureKind {
    /// USBPcap in the guest
    Usb,
    /// usbmon on this computer
    UsbHost,
    /// pktmon
    Network,
    /// Process Monitor
    FilesRegistry,
    /// Pictures of the screen
    Screen,
}

#[derive(Clone, Copy, ValueEnum)]
enum ConfigAction {
    Path,
    Example,
    Check,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("Error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(cli));
    // Standard input is read on a thread that cannot be stopped.
    runtime.shutdown_background();
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{}", Reply::failure(&e).plain());
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let mut picture = None;
    let (tool, args): (String, Value) = match cli.command {
        Command::Serve => return serve::run().await.map(|()| ExitCode::SUCCESS),
        Command::Daemon => return daemon::run().await.map(|()| ExitCode::SUCCESS),
        Command::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "qemu-mcp", &mut std::io::stdout());
            return Ok(ExitCode::SUCCESS);
        }
        Command::Config { action } => return config(action),
        Command::Tools { tool } => return list_tools(tool.as_deref(), cli.json),
        Command::Setup { name } => ("setup".into(), json!({ "vm": name })),
        Command::Doctor { name } => ("doctor".into(), json!({ "vm": name })),
        Command::Vm(VmCommand::Start { purpose }) => ("vm_start".into(), json!({ "purpose": purpose })),
        Command::Vm(VmCommand::Save) => ("vm_save".into(), json!({})),
        Command::Vm(VmCommand::Status) => ("vm_status".into(), json!({})),
        Command::Shot { output } => {
            picture = Some(output);
            ("screenshot".into(), json!({}))
        }
        Command::Run(run) => {
            let args = json!({
                "command": run.command.join(" "), "as": word(run.run_as), "shell": run.shell.map(word),
                "cwd": run.cwd, "timeout_s": run.timeout,
            });
            ("run".into(), args)
        }
        Command::Usb(usb) => {
            let (action, device) = match usb {
                UsbCommand::List => ("list", None),
                UsbCommand::Attach { device } => ("attach", Some(device)),
                UsbCommand::Detach { device } => ("detach", device),
            };
            ("usb".into(), json!({ "action": action, "device": device }))
        }
        Command::Capture(capture) => {
            let args = match capture {
                CaptureCommand::Start { kind, name, folder } => {
                    json!({ "action": "start", "kind": word(kind), "name": name, "host_folder": folder })
                }
                CaptureCommand::Mark { label } => json!({ "action": "mark", "label": label }),
                CaptureCommand::Stop { name } => json!({ "action": "stop", "name": name }),
                CaptureCommand::List => json!({ "action": "list" }),
            };
            ("capture".into(), args)
        }
        Command::Call { tool, arguments } => {
            (tool, serde_json::from_str(&arguments).context("the arguments are not JSON")?)
        }
    };
    let Value::Object(mut args) = args else { bail!("the arguments have to be a JSON object") };
    args.retain(|_, value| !value.is_null());
    if let Some(vm) = cli.vm {
        args.entry("vm").or_insert(vm.into());
    }
    let reply = call(&tool, Value::Object(args)).await?;
    if cli.json {
        println!("{}", serde_json::to_string(&reply)?);
    } else {
        print(&reply, picture)?;
    }
    Ok(if reply.failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

/// The name of a value as the tools spell it.
fn word<T: ValueEnum>(value: T) -> String {
    value.to_possible_value().map(|v| v.get_name().replace('-', "_")).unwrap_or_default()
}

async fn call(tool: &str, args: Value) -> Result<Reply> {
    let config = Config::load()?;
    let session = Session::current(&config.defaults.session_env, &config.hooks.pass_env, false);
    let client = Client::connect(session).await?;
    let mut call = client.call(tool, args)?;
    let shows_progress = std::io::stderr().is_terminal();
    loop {
        match call.next().await? {
            Step::Progress(text) if shows_progress => eprint!("\r\x1b[K{text}"),
            Step::Progress(_) => {}
            Step::Confirm(question) => call.answer(ask(&question)?)?,
            Step::Done(reply) => {
                if shows_progress {
                    eprint!("\r\x1b[K");
                }
                return Ok(reply);
            }
        }
    }
}

/// Only a person at a terminal can agree. There is no switch for it, so that a script or
/// Claude cannot.
fn ask(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        eprintln!("{question}\nThis needs an answer in a terminal.");
        return Ok(false);
    }
    eprint!("\r\x1b[K{question}\nType yes to go on: ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().eq_ignore_ascii_case("yes"))
}

fn print(reply: &Reply, mut picture: Option<PathBuf>) -> Result<()> {
    for block in &reply.blocks {
        match block {
            Block::Text { text } if reply.failed => eprintln!("{text}"),
            Block::Text { text } => println!("{text}"),
            Block::Image { .. } => {
                if let (Some(path), Some(bytes)) = (picture.take(), block.image_bytes()) {
                    std::fs::write(&path, bytes).with_context(|| format!("cannot write {}", path.display()))?;
                    println!("Saved as {}", path.display());
                }
            }
        }
    }
    Ok(())
}

fn config(action: ConfigAction) -> Result<ExitCode> {
    match action {
        ConfigAction::Path => println!("{}", Config::path().display()),
        ConfigAction::Example => print!("{}", include_str!("../../../data/config.example.toml")),
        ConfigAction::Check => {
            let config = Config::load()?;
            let names = config.vm.keys().cloned().collect::<Vec<_>>().join(", ");
            println!("{} is valid. VMs: {names}", Config::path().display());
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn list_tools(only: Option<&str>, as_json: bool) -> Result<ExitCode> {
    let tools = tools::all();
    if as_json {
        let list: Vec<Value> = tools
            .iter()
            .filter(|t| only.is_none_or(|o| o == t.name))
            .map(|t| json!({ "name": t.name, "description": t.description, "arguments": t.schema }))
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(ExitCode::SUCCESS);
    }
    match only {
        Some(name) => {
            let tool = tools.iter().find(|t| t.name == name).with_context(|| format!("there is no tool {name}"))?;
            println!("{}\n\n{}", tool.description, serde_json::to_string_pretty(&tool.schema["properties"])?);
        }
        None => {
            for tool in &tools {
                println!("{:<14} {}", tool.name, tool.title);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn values_are_spelled_like_the_tools_do() {
        assert_eq!(word(CaptureKind::FilesRegistry), "files_registry");
    }
}
