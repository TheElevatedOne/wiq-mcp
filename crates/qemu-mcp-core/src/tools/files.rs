use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use qemu_mcp_proto::FileEntry;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{Context, count};
use crate::config::Os;
use crate::guest::tail;
use crate::reply::{Reply, from_guest, hinted, human_size};
use crate::vm::Vm;

/// More files than this in one call are probably a mistake.
const MANY: usize = 5000;

fn separator(vm: &Vm) -> char {
    if vm.config.os == Os::Windows { '\\' } else { '/' }
}

fn join(vm: &Vm, folder: &str, name: &str) -> String {
    let separator = separator(vm);
    let name = name.replace(['/', '\\'], &separator.to_string());
    format!("{}{separator}{name}", folder.trim_end_matches(['/', '\\']))
}

fn guest_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(path)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PushArgs {
    vm: Option<String>,
    /// Files or folders on the host, relative to the project.
    host_paths: Vec<String>,
    /// Folder in the guest. It is created if it does not exist.
    guest_folder: String,
}

pub async fn push(cx: &Context, args: PushArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let mut files: Vec<(PathBuf, String)> = Vec::new();
    for path in &args.host_paths {
        let path = cx.readable(&vm, path)?;
        let name = path.file_name().context("this folder has no name")?.to_string_lossy().into_owned();
        if path.is_dir() {
            walk(&path, &name, &mut files)?;
        } else {
            files.push((path, name));
        }
    }
    if files.is_empty() {
        bail!("there is nothing to copy");
    }
    let mut lines = Vec::new();
    let mut total = 0;
    for (index, (path, name)) in files.iter().enumerate() {
        cx.progress(format!("Copying {} of {}: {name}", index + 1, files.len()));
        let to = join(&vm, &args.guest_folder, name);
        let done = vm.guest.push(path, &to).await.with_context(|| format!("copying {}", path.display()))?;
        total += done.size;
        lines.push(format!("{to}  {}  sha256 {}", human_size(done.size), done.sha256));
    }
    Ok(Reply::text(format!("{}, {}:\n{}", count(files.len(), "file"), human_size(total), short_list(&lines))))
}

fn walk(folder: &Path, prefix: &str, files: &mut Vec<(PathBuf, String)>) -> Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        // Links could lead out of the allowed folders.
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&entry.path(), &name, files)?;
        } else if kind.is_file() {
            files.push((entry.path(), name));
        }
        if files.len() > MANY {
            bail!("{} holds more than {MANY} files. Pack it first", folder.display());
        }
    }
    Ok(())
}

fn short_list(lines: &[String]) -> String {
    const SHOWN: usize = 40;
    let mut text = lines.iter().take(SHOWN).cloned().collect::<Vec<_>>().join("\n");
    if lines.len() > SHOWN {
        text += &format!("\n… and {} more", lines.len() - SHOWN);
    }
    text
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullArgs {
    vm: Option<String>,
    /// Files or folders in the guest. The last part may be a pattern such as *.log.
    guest_paths: Vec<String>,
    /// Folder on the host, relative to the project. The captures folder without it.
    host_folder: Option<String>,
    /// Replace what has the same name on the host. Without it the copy gets a number, such
    /// as log-2.txt.
    #[serde(default)]
    overwrite: bool,
}

pub async fn pull(cx: &Context, args: PullArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let to = match &args.host_folder {
        Some(folder) => cx.writable(&vm, &cx.host_path(folder))?,
        None => cx.output_dir(&vm)?,
    };
    let mut files: Vec<(FileEntry, String)> = Vec::new();
    let mut taken = HashSet::new();
    for path in &args.guest_paths {
        let (folder, name) = path.trim_end_matches(['/', '\\']).rsplit_once(['/', '\\']).unwrap_or((".", path));
        let found = vm.guest.list(folder, Some(name), false, MANY).await?;
        if found.is_empty() {
            return Err(hinted(format!("the guest has no {path}"), "look with file_list"));
        }
        for entry in found {
            let base =
                free_name(guest_name(&entry.path), &mut taken, |name| !args.overwrite && to.join(clean(name)).exists());
            if !entry.dir {
                files.push((entry, base));
                continue;
            }
            let below = vm.guest.list(&entry.path, None, true, MANY).await?;
            if below.len() >= MANY {
                bail!("{path} holds more than {MANY} files. Pack it first, for example with tar.exe");
            }
            for inner in below {
                if !inner.dir {
                    let rest = inner.path[entry.path.len().min(inner.path.len())..].replace('\\', "/");
                    files.push((inner, format!("{base}/{}", rest.trim_start_matches('/'))));
                }
            }
        }
    }
    let mut lines = Vec::new();
    let mut total = 0;
    for (index, (entry, name)) in files.iter().enumerate() {
        cx.progress(format!("Copying {} of {}: {name}", index + 1, files.len()));
        let target = to.join(clean(name));
        let done = vm.guest.pull(&entry.path, &target).await.with_context(|| format!("copying {}", entry.path))?;
        total += done.size;
        lines.push(format!("{}  {}  sha256 {}", target.display(), human_size(done.size), done.sha256));
    }
    Ok(Reply::text(format!("{}, {}:\n{}", count(files.len(), "file"), human_size(total), short_list(&lines))))
}

/// `name`, or with a number if it was used in this call or exists already.
fn free_name(name: &str, taken: &mut HashSet<String>, exists: impl Fn(&str) -> bool) -> String {
    let (stem, extension) = match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    };
    let numbered = (2..).map(|n| format!("{stem}-{n}{extension}"));
    let free = std::iter::once(name.to_owned()).chain(numbered).find(|n| !taken.contains(n) && !exists(n));
    let free = free.unwrap_or_else(|| name.to_owned());
    taken.insert(free.clone());
    free
}

/// The guest chooses these names, so they must not lead out of the target folder.
fn clean(name: &str) -> PathBuf {
    name.split('/').filter(|part| !part.is_empty() && *part != "." && *part != "..").collect()
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    vm: Option<String>,
    path: String,
    /// Only the last lines.
    tail_lines: Option<usize>,
}

pub async fn read(cx: &Context, args: ReadArgs) -> Result<Reply> {
    const LIMIT: usize = 32 << 20;
    let vm = cx.vm(&args.vm)?;
    let start = async |max: usize| {
        let mut bytes = Vec::new();
        let keep = |part: &[u8]| {
            bytes.extend_from_slice(part);
            Ok(())
        };
        vm.guest.read_file(&args.path, Some(max as u64), keep).await?;
        anyhow::Ok(bytes)
    };
    let mut bytes = match args.tail_lines {
        Some(_) => vm.guest.read_end(&args.path, LIMIT).await?,
        None => start(LIMIT).await?,
    };
    let mut cut = bytes.len() >= LIMIT;
    if cut && args.tail_lines.is_some() {
        // That a text is UTF-16 stands only at its beginning.
        let mark = start(2).await?;
        if matches!(mark[..], [0xff, 0xfe] | [0xfe, 0xff]) {
            bytes.splice(..0, mark);
        }
    }
    let Some(mut text) = decode(&bytes) else {
        let least = if cut { "at least " } else { "" };
        return Err(hinted(
            format!("{} is not a text file ({least}{})", args.path, human_size(bytes.len() as u64)),
            "copy it to the host with file_pull",
        ));
    };
    if let Some(lines) = args.tail_lines {
        let all: Vec<&str> = text.lines().collect();
        // What was left out before the wanted lines is nothing to talk about.
        cut &= all.len() <= lines;
        text = all[all.len().saturating_sub(lines)..].join("\n");
    }
    let mut reply = Reply::text(from_guest(&args.path, &text));
    if cut {
        let part = if args.tail_lines.is_some() { "last" } else { "first" };
        reply = reply.and_text(format!("Only the {part} {} were read.", human_size(LIMIT as u64)));
    }
    Ok(reply)
}

/// Text in UTF-8 or UTF-16, which many Windows programs write.
pub fn decode(bytes: &[u8]) -> Option<String> {
    let wide = |bytes: &[u8], from: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| from(*c)).collect();
        String::from_utf16_lossy(&units)
    };
    let text = match bytes {
        [0xff, 0xfe, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => wide(rest, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ if bytes.iter().take(8192).any(|b| *b == 0) => return None,
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    Some(text.replace("\r\n", "\n"))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteArgs {
    vm: Option<String>,
    path: String,
    content: String,
}

pub async fn write(cx: &Context, args: WriteArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let done = vm.guest.write_file(&args.path, args.content.as_bytes()).await?;
    Ok(Reply::text(format!("Wrote {} to {}.", human_size(done.size), args.path)))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListArgs {
    vm: Option<String>,
    path: String,
    /// Names to show, such as *.log.
    pattern: Option<String>,
    #[serde(default)]
    recursive: bool,
    /// At most this many entries, 200 by default.
    max: Option<usize>,
}

pub async fn list(cx: &Context, args: ListArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let max = args.max.unwrap_or(200).clamp(1, MANY);
    let entries = vm.guest.list(&args.path, args.pattern.as_deref(), args.recursive, max).await?;
    if entries.is_empty() {
        return Ok(Reply::text(format!("Nothing in {}.", args.path)));
    }
    let lines: Vec<String> = entries
        .iter()
        .map(|e| {
            let time = chrono::DateTime::from_timestamp_millis(e.modified_ms)
                .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            let size = if e.dir { "folder".into() } else { human_size(e.size) };
            format!("{time}  {size:>10}  {}", tail(&e.path, 400))
        })
        .collect();
    let mut head = if entries.len() == 1 { "1 entry".into() } else { format!("{} entries", entries.len()) };
    if entries.len() == max {
        head += ", and perhaps more: use pattern or a larger max";
    }
    Ok(Reply::text(head).and_text(from_guest("files", &lines.join("\n"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_the_guest_stay_inside() {
        assert_eq!(clean("a/../../b//c.txt"), PathBuf::from("a/b/c.txt"));
    }

    #[test]
    fn a_copy_never_replaces_another_file() {
        let mut taken = HashSet::new();
        let mut name = |name| free_name(name, &mut taken, |n| n == "log.txt" || n == "log-2.txt");
        assert_eq!(
            [name("log.txt"), name("log.txt"), name("Logs"), name("Logs")],
            ["log-3.txt", "log-4.txt", "Logs", "Logs-2"]
        );
        assert_eq!(name(".config"), ".config");
    }

    #[test]
    fn text_in_utf16_is_read() {
        assert_eq!(decode(&[0xff, 0xfe, b'h', 0, b'i', 0]).unwrap(), "hi");
        assert!(decode(b"MZ\0\0").is_none());
    }

    #[test]
    fn names() {
        assert_eq!(guest_name(r"C:\a\b\"), "b");
    }
}
