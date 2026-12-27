//! Files and registry of the guest at two moments, and what differs.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use flate2::read::MultiGzDecoder;
use qemu_mcp_proto::{Op, StateLine};

use crate::guest::helper::Event;
use crate::reply::human_size;
use crate::vm::Vm;

pub const FOLDERS: [&str; 7] = [
    r"C:\Program Files",
    r"C:\Program Files (x86)",
    r"C:\ProgramData",
    r"C:\Users",
    r"C:\Windows\System32\drivers",
    r"C:\Windows\System32\Tasks",
    r"C:\Windows\System32\DriverStore\FileRepository",
];
pub const REGISTRY: [&str; 3] = [r"HKLM\SOFTWARE", r"HKLM\SYSTEM\CurrentControlSet", r"HKCU"];

pub fn folder(vm: &Vm) -> PathBuf {
    crate::state_dir().join("points").join(&vm.name)
}

/// Records the present state. Returns how many files and values it holds.
pub async fn take(vm: &Vm, name: &str, folders: Vec<String>, registry: Vec<String>) -> Result<u64> {
    let dir = folder(vm);
    std::fs::create_dir_all(&dir)?;
    let part = dir.join(format!("{name}.part"));
    let mut file = std::fs::File::create(&part)?;
    let mut exchange = vm.guest.helper().await?.open(Op::State { folders, registry }).await?;
    let count = loop {
        match exchange.next().await? {
            Event::Bytes(bytes) => file.write_all(&bytes)?,
            Event::End => {}
            Event::Done(value) => break value.as_u64().unwrap_or(0),
        }
    };
    drop(file);
    std::fs::rename(part, dir.join(format!("{name}.gz")))?;
    Ok(count)
}

fn lines(path: &Path) -> Result<impl Iterator<Item = StateLine>> {
    let file = std::fs::File::open(path).with_context(|| format!("there is no point {}", path.display()))?;
    let reader = BufReader::new(MultiGzDecoder::new(BufReader::new(file)));
    Ok(reader.lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(&l).ok()))
}

#[derive(Default)]
pub struct Diff {
    pub files_added: Vec<String>,
    pub files_changed: Vec<String>,
    pub files_removed: Vec<String>,
    pub registry_added: Vec<String>,
    pub registry_changed: Vec<String>,
    pub registry_removed: Vec<String>,
    /// Changes in places that always change.
    pub noise: usize,
}

pub fn compare(before: &Path, after: &Path) -> Result<Diff> {
    let mut old: HashMap<String, String> = lines(before)?.map(split).collect();
    let mut diff = Diff::default();
    for line in lines(after)? {
        let is_file = matches!(line, StateLine::File(..));
        let (name, now) = split(line);
        let was = old.remove(&name);
        if was.as_deref() == Some(now.as_str()) {
            continue;
        }
        if is_noise(&name) {
            diff.noise += 1;
            continue;
        }
        match (is_file, was) {
            (true, None) => diff.files_added.push(describe_file(&name, &now)),
            (true, Some(_)) => diff.files_changed.push(describe_file(&name, &now)),
            (false, None) => diff.registry_added.push(describe_value(&name, &now)),
            (false, Some(was)) => diff.registry_changed.push(format!("{} (was {was})", describe_value(&name, &now))),
        }
    }
    for name in old.into_keys() {
        if is_noise(&name) {
            diff.noise += 1;
        } else if name.starts_with("HK") {
            diff.registry_removed.push(name.replace('\0', " : "));
        } else {
            diff.files_removed.push(name);
        }
    }
    for list in [
        &mut diff.files_added,
        &mut diff.files_changed,
        &mut diff.files_removed,
        &mut diff.registry_added,
        &mut diff.registry_changed,
        &mut diff.registry_removed,
    ] {
        list.sort();
    }
    Ok(diff)
}

/// What a line is about, and its content.
fn split(line: StateLine) -> (String, String) {
    match line {
        StateLine::File(path, size, time) => (path, format!("{size} {time}")),
        StateLine::Value(key, name, data) => (format!("{key}\0{name}"), data),
        StateLine::Key(key) => (key, String::new()),
    }
}

fn describe_file(path: &str, content: &str) -> String {
    let size = content.split(' ').next().and_then(|s| s.parse().ok()).unwrap_or(0);
    format!("{path}  {}", human_size(size))
}

fn describe_value(name: &str, data: &str) -> String {
    match name.split_once('\0') {
        Some((key, "")) => format!("{key} : (default) = {data}"),
        Some((key, value)) => format!("{key} : {value} = {data}"),
        None => format!("{name}\\"),
    }
}

pub fn is_noise(name: &str) -> bool {
    const PLACES: [&str; 32] = [
        r"\appdata\local\temp\",
        r"\appdata\local\microsoft\windows\",
        r"\appdata\local\packages\",
        r"\appdata\local\microsoft\edge",
        r"\appdata\local\microsoft\event viewer",
        r"\programdata\microsoft\windows\wer",
        r"\programdata\microsoft\windows defender",
        r"\programdata\microsoft\diagnosis",
        r"\programdata\microsoft\search",
        r"\programdata\usoshared",
        r"\programdata\usoprivate",
        r"\programdata\qemu-mcp",
        r"\programdata\package cache\",
        r"\programdata\microsoft\edgeupdate",
        r"\programdata\microsoft\windows\apprepository",
        r"\programdata\microsoft\windows\wfp",
        r"\programdata\regid.1991-06.com.microsoft",
        r"\cryptneturlcache\",
        r"\microsoft.winget.source_",
        r"\drivers\driverdata\logfiles",
        r"\windows\prefetch\",
        r"\windows\logs\",
        r"\ntuser.dat",
        r"hkcu\software\microsoft\windows\currentversion\explorer",
        r"\microsoft\windows\currentversion\vfuprovider",
        r"\microsoft\windows nt\currentversion\notifications",
        r"\microsoft\windows\currentversion\bits",
        r"\microsoft\windows search",
        r"\microsoft\windows\currentversion\search",
        r"\currentcontrolset\services\bam",
        r"\microsoft\windows nt\currentversion\schedule",
        r"\microsoft\windows\currentversion\cloudstore",
    ];
    /// Installers write here: which program opens a type of file, and what starts by itself.
    const WANTED: [&str; 2] = [r"\explorer\fileexts\", r"\explorer\startupapproved\"];
    let name = name.to_lowercase();
    PLACES.iter().any(|p| name.contains(p)) && !WANTED.iter().any(|w| name.contains(w))
}

/// The findings that matter most first, then examples of each kind.
pub fn report(diff: &Diff) -> (String, String) {
    let registry = || diff.registry_added.iter().chain(&diff.registry_changed);
    let services = |line: &&String| {
        let lower = line.to_lowercase();
        lower.contains(r"\currentcontrolset\services\")
            && (lower.contains(": imagepath =") || lower.contains(": start ="))
    };
    let autostart = |line: &&String| {
        let lower = line.to_lowercase();
        lower.contains(r"\currentversion\run : ") || lower.contains(r"\currentversion\runonce : ")
    };
    let programs = |line: &&String| {
        let lower = line.to_lowercase();
        lower.contains(r"\currentversion\uninstall\") && lower.contains(": displayname =")
    };
    let files = || diff.files_added.iter().chain(&diff.files_changed);
    let has = |part: &'static str| move |line: &&String| line.to_lowercase().contains(part);
    let mut startup: Vec<&String> = registry().filter(autostart).collect();
    startup.extend(files().filter(has(r"\start menu\programs\startup\")));
    startup.extend(files().filter(has(r"\system32\tasks\")));

    let mut all = String::new();
    let mut short = String::new();
    let mut section = |title: &str, lines: Vec<&String>, shown: usize| {
        if lines.is_empty() {
            return;
        }
        let head = format!("\n{title} ({}):\n", lines.len());
        all += &head;
        short += &head;
        for (index, line) in lines.iter().enumerate() {
            all += &format!("  {line}\n");
            if index < shown {
                short += &format!("  {line}\n");
            }
        }
        if lines.len() > shown {
            short += &format!("  … {} more in the full report\n", lines.len() - shown);
        }
    };
    section("Programs", registry().filter(programs).collect(), 20);
    section("Services and drivers", registry().filter(services).collect(), 30);
    section("Autostart and scheduled tasks", startup, 20);
    section("Files added, by folder", by_folder(&diff.files_added).iter().collect(), 25);
    section("Files added", diff.files_added.iter().collect(), 15);
    section("Files changed", diff.files_changed.iter().collect(), 25);
    section("Files removed", diff.files_removed.iter().collect(), 15);
    section("Registry added", diff.registry_added.iter().collect(), 25);
    section("Registry changed", diff.registry_changed.iter().collect(), 25);
    section("Registry removed", diff.registry_removed.iter().collect(), 15);
    let noise = format!("\n{} changes in places that always change were left out.\n", diff.noise);
    (short + &noise, all + &noise)
}

fn by_folder(files: &[String]) -> Vec<String> {
    let mut folders: BTreeMap<String, usize> = BTreeMap::new();
    for file in files {
        let parts: Vec<&str> = file.split('\\').collect();
        let depth = if parts.get(1).is_some_and(|p| *p == "Users") { 6 } else { 4 };
        *folders.entry(parts[..parts.len().saturating_sub(1).min(depth)].join("\\")).or_default() += 1;
    }
    folders.into_iter().map(|(folder, n)| format!("{folder}  {n}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    fn point(path: &Path, lines: &[StateLine]) {
        let mut gz = GzEncoder::new(std::fs::File::create(path).unwrap(), Compression::fast());
        for line in lines {
            writeln!(gz, "{}", serde_json::to_string(line).unwrap()).unwrap();
        }
        gz.finish().unwrap();
    }

    #[test]
    fn noise_leaves_what_installers_do() {
        let explorer = r"Software\Microsoft\Windows\CurrentVersion\Explorer";
        assert!(is_noise(&format!(r"HKCU\{explorer}\UserAssist\{{CEBFF5CD}}\Count")));
        assert!(!is_noise(&format!(r"HKCU\{explorer}\FileExts\.flac\OpenWithProgids")));
        assert!(!is_noise(&format!(r"HKLM\{explorer}\ShellIconOverlayIdentifiers\Vendor")));
    }

    #[test]
    fn an_installation_is_described() {
        let dir = std::env::temp_dir().join(format!("qemu-mcp-diff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |p: &str, size| StateLine::File(p.into(), size, 1);
        let value = |k: &str, n: &str, d: &str| StateLine::Value(k.into(), n.into(), d.into());
        let run = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
        point(&dir.join("a"), &[file(r"C:\x.txt", 1), file(r"C:\gone", 1), value(run, "Old", "1")]);
        point(
            &dir.join("b"),
            &[
                file(r"C:\x.txt", 2),
                file(r"C:\Program Files\App\app.exe", 3),
                file(r"C:\Users\A\AppData\Local\Temp\t", 3),
                value(run, "Old", "1"),
                value(run, "App", "app.exe"),
                value(r"HKLM\SYSTEM\CurrentControlSet\Services\AppSvc", "ImagePath", "svc.exe"),
            ],
        );
        let diff = compare(&dir.join("a"), &dir.join("b")).unwrap();
        assert_eq!((diff.files_added.len(), diff.files_changed.len(), diff.files_removed.len()), (1, 1, 1));
        assert_eq!((diff.registry_added.len(), diff.registry_removed.len(), diff.noise), (2, 0, 1));
        let (short, _) = report(&diff);
        assert!(short.contains("Autostart and scheduled tasks (1)") && short.contains("AppSvc"), "{short}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
