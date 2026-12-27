//! Programs of the guest that Claude can talk to directly: MCP servers, ports, web views.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use qemu_mcp_proto::Op;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::Message;

use super::Context;
use crate::guest::helper::{Event, Exchange};
use crate::reply::{Reply, from_guest, hinted};
use crate::vm::Vm;

// -------------------------------------------------------------------- ports

/// A port of the guest that is open on this computer.
pub struct Forward {
    pub local: u16,
    task: AbortHandle,
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn open_forward(vm: &Arc<Vm>, guest_port: u16, local: u16) -> Result<u16> {
    if let Some(forward) = vm.state().forwards.get(&guest_port) {
        return Ok(forward.local);
    }
    vm.guest.helper().await?;
    let listener = TcpListener::bind(("127.0.0.1", local)).await.with_context(|| format!("port {local} is taken"))?;
    let local = listener.local_addr()?.port();
    let target = Arc::downgrade(vm);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Some(vm) = target.upgrade() else { break };
            tokio::spawn(async move {
                let link = async { vm.guest.helper().await?.open(Op::TcpOpen { port: guest_port }).await };
                if let Ok(exchange) = link.await {
                    let _ = pump(stream, exchange).await;
                }
            });
        }
    })
    .abort_handle();
    vm.state().forwards.insert(guest_port, Forward { local, task });
    Ok(local)
}

async fn pump(mut stream: TcpStream, mut exchange: Exchange) -> Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    let (mut read, mut write) = stream.split();
    let mut open = true;
    loop {
        tokio::select! {
            n = read.read(&mut buffer), if open => match n? {
                0 => {
                    open = false;
                    exchange.finish_sending().await?;
                }
                n => exchange.send(&buffer[..n]).await?,
            },
            event = exchange.next() => match event? {
                Event::Bytes(bytes) => write.write_all(&bytes).await?,
                Event::End | Event::Done(_) => return Ok(()),
            },
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForwardArgs {
    vm: Option<String>,
    /// Port on the guest's localhost. Lists the open ones without it.
    guest_port: Option<u16>,
    /// Port on the host. A free one is chosen by default.
    #[serde(default)]
    host_port: u16,
    #[serde(default)]
    close: bool,
}

pub async fn forward(cx: &Context, args: ForwardArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let Some(port) = args.guest_port else {
        let state = vm.state();
        let lines: Vec<String> =
            state.forwards.iter().map(|(guest, f)| format!("guest {guest} is 127.0.0.1:{} here", f.local)).collect();
        return Ok(Reply::text(if lines.is_empty() { "No port is forwarded.".into() } else { lines.join("\n") }));
    };
    if args.close {
        let closed = vm.state().forwards.remove(&port).is_some();
        return Ok(Reply::text(if closed { "Closed." } else { "This port was not forwarded." }));
    }
    let local = open_forward(&vm, port, args.host_port).await?;
    Ok(Reply::text(format!("Port {port} of the guest is 127.0.0.1:{local} on this computer until vm_save.")))
}

// -------------------------------------------------------------------- MCP servers

/// An MCP server in the guest, spoken to over its standard input and output.
pub struct Pipe {
    outgoing: mpsc::Sender<Vec<u8>>,
    answers: broadcast::Sender<Value>,
    next: AtomicU64,
    task: AbortHandle,
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Pipe {
    async fn start(vm: &Arc<Vm>, program: String, args: Vec<String>, cwd: Option<String>) -> Result<Arc<Self>> {
        let mut exchange = vm.guest.helper().await?.open(Op::PipeOpen { program, args, cwd }).await?;
        let (outgoing, mut queue) = mpsc::channel::<Vec<u8>>(16);
        let (answers, _) = broadcast::channel(64);
        let to = answers.clone();
        let task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            loop {
                tokio::select! {
                    line = queue.recv() => match line {
                        Some(line) => if exchange.send(&line).await.is_err() { break },
                        None => break,
                    },
                    event = exchange.next() => match event {
                        Ok(Event::Bytes(bytes)) => {
                            buffer.extend(bytes);
                            while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
                                let line: Vec<u8> = buffer.drain(..=end).collect();
                                if let Ok(value) = serde_json::from_slice(&line) {
                                    let _ = to.send(value);
                                }
                            }
                        }
                        _ => break,
                    },
                }
            }
        })
        .abort_handle();
        let pipe = Arc::new(Self { outgoing, answers, next: AtomicU64::new(1), task });
        let hello = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "qemu-mcp", "version": crate::ipc::VERSION },
        });
        pipe.request("initialize", hello, Duration::from_secs(60)).await.context("the server did not start")?;
        pipe.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await?;
        Ok(pipe)
    }

    async fn send(&self, message: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        self.outgoing.send(line).await.map_err(|_| anyhow!("the MCP server has ended"))
    }

    async fn request(&self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut answers = self.answers.subscribe();
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await?;
        let answer = async {
            loop {
                // The channel stays open when the server dies, so look at the task as well.
                match tokio::time::timeout(Duration::from_secs(1), answers.recv()).await {
                    Ok(Ok(value)) if value["id"] == id && value.get("method").is_none() => return Ok(value),
                    Err(_) if self.task.is_finished() => bail!("the MCP server has ended"),
                    Ok(Err(broadcast::error::RecvError::Closed)) => bail!("the MCP server has ended"),
                    _ => {}
                }
            }
        };
        let mut answer = tokio::time::timeout(limit, answer)
            .await
            .with_context(|| format!("no answer to {method} within {} s", limit.as_secs()))??;
        if let Some(error) = answer.get("error") {
            bail!("{method}: {}", error["message"].as_str().unwrap_or("unknown error"));
        }
        Ok(answer["result"].take())
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum GuestMcpAction {
    Start,
    /// The server's tools with their arguments.
    Tools,
    Call,
    Stop,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuestMcpArgs {
    vm: Option<String>,
    /// start if program is given, call if tool is given, else tools.
    action: Option<GuestMcpAction>,
    /// Your name for the server.
    server: String,
    /// For start: the program in the guest.
    program: Option<String>,
    /// For start: its arguments.
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
    /// For call.
    tool: Option<String>,
    /// For call: the arguments of the tool.
    #[serde(default)]
    arguments: serde_json::Map<String, Value>,
}

pub async fn guest_mcp(cx: &Context, args: GuestMcpArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let action = args.action.unwrap_or(match (&args.program, &args.tool) {
        (Some(_), _) => GuestMcpAction::Start,
        (None, Some(_)) => GuestMcpAction::Call,
        (None, None) => GuestMcpAction::Tools,
    });
    if let GuestMcpAction::Start = action {
        let Some(program) = args.program else { bail!("name the program of the server") };
        let pipe = Pipe::start(&vm, program, args.args, args.cwd).await?;
        vm.state().pipes.insert(args.server.clone(), pipe.clone());
        return tools_of(&args.server, &pipe).await;
    }
    if let GuestMcpAction::Stop = action {
        let stopped = vm.state().pipes.remove(&args.server).is_some();
        return Ok(Reply::text(if stopped { "Stopped." } else { "This server was not running." }));
    }
    let pipe = vm.state().pipes.get(&args.server).cloned();
    let Some(pipe) = pipe else {
        return Err(hinted(format!("no server \"{}\" is running", args.server), "call guest_mcp with action=start"));
    };
    if let GuestMcpAction::Tools = action {
        return tools_of(&args.server, &pipe).await;
    }
    let Some(tool) = args.tool else { bail!("name the tool") };
    let params = json!({ "name": tool, "arguments": args.arguments });
    let result = pipe.request("tools/call", params, Duration::from_secs(600)).await?;
    let mut reply = Reply::default();
    for block in result["content"].as_array().into_iter().flatten() {
        match (block["type"].as_str(), block["data"].as_str()) {
            (Some("text"), _) => {
                let text = block["text"].as_str().unwrap_or_default();
                reply = reply.and_text(from_guest(&format!("{} {tool}", args.server), text));
            }
            (Some("image"), Some(data)) => reply.blocks.push(crate::reply::Block::Image {
                data: data.into(),
                mime: block["mimeType"].as_str().unwrap_or("image/png").into(),
            }),
            _ => reply = reply.and_text(from_guest(&tool, &block.to_string())),
        }
    }
    reply.failed = result["isError"].as_bool().unwrap_or(false);
    Ok(reply)
}

async fn tools_of(server: &str, pipe: &Pipe) -> Result<Reply> {
    let result = pipe.request("tools/list", json!({}), Duration::from_secs(60)).await?;
    let lines: Vec<String> = result["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            let text = t["description"].as_str().unwrap_or_default();
            let arguments = &t["inputSchema"]["properties"];
            format!(
                "{}: {}\n  arguments: {arguments}",
                t["name"].as_str().unwrap_or("?"),
                crate::reply::head(text, 500)
            )
        })
        .collect();
    Ok(Reply::text(format!("The server {server} runs in the VM. Use its tools with action=call."))
        .and_text(from_guest("tools", &lines.join("\n"))))
}

// -------------------------------------------------------------------- DevTools

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum DevtoolsAction {
    Pages,
    /// Run JavaScript and return its value. Promises are awaited.
    Eval,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DevtoolsArgs {
    vm: Option<String>,
    /// The devtools_port given to launch.
    port: u16,
    /// eval if script is given, else pages.
    action: Option<DevtoolsAction>,
    /// Part of the title or URL of the page. The first page without it.
    page: Option<String>,
    /// JavaScript for eval, such as document.querySelector('#save').click()
    script: Option<String>,
}

pub async fn devtools(cx: &Context, args: DevtoolsArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let local = open_forward(&vm, args.port, 0).await?;
    let pages: Vec<Value> = http_json(local, "/json/list").await.map_err(|e| {
        hinted(format!("no DevTools at port {}: {e:#}", args.port), "close the app and launch it with devtools_port")
    })?;
    let pages: Vec<&Value> = pages.iter().filter(|p| p["webSocketDebuggerUrl"].is_string()).collect();
    let text = |page: &Value, key: &str| page[key].as_str().unwrap_or_default().to_owned();
    let action =
        args.action.unwrap_or(if args.script.is_some() { DevtoolsAction::Eval } else { DevtoolsAction::Pages });
    if let DevtoolsAction::Pages = action {
        let lines: Vec<String> = pages
            .iter()
            .map(|p| format!("{}  \"{}\"  {}", text(p, "type"), text(p, "title"), text(p, "url")))
            .collect();
        return Ok(Reply::text(from_guest("pages", &lines.join("\n"))));
    }
    let Some(script) = args.script else { bail!("give a script") };
    let wanted = args.page.unwrap_or_default().to_lowercase();
    let page = pages
        .iter()
        .filter(|p| !wanted.is_empty() || p["type"] == "page")
        .find(|p| (text(p, "title") + &text(p, "url")).to_lowercase().contains(&wanted))
        .context("no such page. Call devtools without an action to list them")?;
    // The URL names the port in the guest; here it is another one.
    let path = text(page, "webSocketDebuggerUrl");
    let path =
        path.split_once("://").and_then(|(_, r)| r.split_once('/')).map(|(_, p)| p.to_owned()).unwrap_or_default();
    let stream = TcpStream::connect(("127.0.0.1", local)).await?;
    let url = format!("ws://127.0.0.1:{}/{path}", args.port);
    let (mut socket, _) = tokio_tungstenite::client_async(url, stream).await?;
    let params = json!({ "expression": script, "awaitPromise": true, "returnByValue": true, "userGesture": true });
    let message = json!({ "id": 1, "method": "Runtime.evaluate", "params": params }).to_string();
    socket.send(Message::text(message)).await?;
    let answer = async {
        while let Some(message) = socket.next().await {
            if let Message::Text(text) = message? {
                let value: Value = serde_json::from_str(&text)?;
                if value["id"] == 1 {
                    return Ok(value);
                }
            }
        }
        bail!("the page was closed")
    };
    let answer =
        tokio::time::timeout(Duration::from_secs(120), answer).await.context("the script takes too long")??;
    let result = &answer["result"];
    if let Some(problem) = result.get("exceptionDetails") {
        let what = problem["exception"]["description"].as_str().or(problem["text"].as_str()).unwrap_or("unknown");
        bail!("the script failed: {what}");
    }
    let value = match &result["result"]["value"] {
        Value::Null => result["result"]["description"].as_str().unwrap_or("undefined").to_owned(),
        Value::String(text) => text.clone(),
        value => serde_json::to_string_pretty(value)?,
    };
    Ok(Reply::text(from_guest("value of the script", &value)))
}

async fn http_json<T: serde::de::DeserializeOwned>(port: u16, path: &str) -> Result<T> {
    let answer = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        // Chromium leaves the connection open although it was asked to close it.
        let mut answer = Vec::new();
        while !is_whole(&answer) && stream.read_buf(&mut answer).await? > 0 {}
        Ok::<_, anyhow::Error>(answer)
    };
    let answer = tokio::time::timeout(Duration::from_secs(10), answer).await.context("no answer")??;
    let (_, body) = head_and_body(&answer).context("no answer")?;
    Ok(serde_json::from_slice(body)?)
}

fn head_and_body(answer: &[u8]) -> Option<(&[u8], &[u8])> {
    let split = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
    Some((&answer[..split], &answer[split + 4..]))
}

/// Whether as much has arrived as the HTTP answer promises.
fn is_whole(answer: &[u8]) -> bool {
    let Some((head, body)) = head_and_body(answer) else { return false };
    let length = String::from_utf8_lossy(head).lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
    });
    length.is_some_and(|length| body.len() >= length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_http_answer_ends_where_its_length_says() {
        assert!(!is_whole(b""));
        assert!(!is_whole(b"HTTP/1.1 200 OK\r\nContent-Length:4\r\n"));
        assert!(!is_whole(b"HTTP/1.1 200 OK\r\nContent-Length:4\r\n\r\n[1"));
        assert!(is_whole(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\n[12]"));
        // Without a length only the end of the connection tells.
        assert!(!is_whole(b"HTTP/1.1 200 OK\r\n\r\n[12]"));
    }
}
