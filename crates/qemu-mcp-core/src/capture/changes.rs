//! What programs have changed, from the CSV of Process Monitor. It has a line for every access,
//! hundreds of thousands in a minute, and nearly all of them only read.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::Result;

use crate::state_diff::is_noise;

/// Busy all the time, whatever the user does. Shown last.
const BACKGROUND: [&str; 13] = [
    "backgroundtaskhost.exe",
    "compattelrunner.exe",
    "lsass.exe",
    "msmpeng.exe",
    "runtimebroker.exe",
    "searchhost.exe",
    "searchindexer.exe",
    "searchprotocolhost.exe",
    "services.exe",
    "svchost.exe",
    "taskhostw.exe",
    "tiworker.exe",
    "wmiprvse.exe",
];
const PER_PROGRAM: usize = 15;
const PROGRAMS: usize = 12;
/// So many files of one folder are still listed one by one.
const SAME_FOLDER: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    Created,
    Written,
    Renamed,
    Deleted,
    Set,
    Started,
    Connected,
}

impl Verb {
    fn of(operation: &str, detail: &str) -> Option<Self> {
        Some(match operation {
            "CreateFile" if detail.contains("OpenResult: Created") => Self::Created,
            "RegCreateKey" if detail.contains("REG_CREATED_NEW_KEY") => Self::Created,
            "WriteFile" => Self::Written,
            "RegSetValue" => Self::Set,
            "RegDeleteKey" | "RegDeleteValue" => Self::Deleted,
            "Process Create" => Self::Started,
            "TCP Connect" => Self::Connected,
            _ if operation.starts_with("SetRenameInformation") => Self::Renamed,
            _ if operation.starts_with("SetDispositionInformation")
                && (detail.contains("DISPOSITION_DELETE") || detail.contains("Delete: True")) =>
            {
                Self::Deleted
            }
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Written => "written",
            Self::Renamed => "renamed",
            Self::Deleted => "deleted",
            Self::Set => "set",
            Self::Started => "started",
            Self::Connected => "connected",
        }
    }
}

/// One change of a program, the first of its kind for this path.
struct Change {
    verb: Verb,
    path: String,
    more: String,
    /// Was made and removed again.
    gone: bool,
}

pub fn summary(csv: &Path) -> Result<String> {
    summarize(BufReader::new(std::fs::File::open(csv)?))
}

fn summarize(mut csv: impl BufRead) -> Result<String> {
    let mut events = 0usize;
    let mut programs: HashMap<String, Vec<Change>> = HashMap::new();
    let mut known: HashMap<(String, String), usize> = HashMap::new();
    let mut line = Vec::new();
    // "Time of Day","Process Name","PID","Operation","Path","Result","Detail"
    loop {
        line.clear();
        if csv.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        events += 1;
        let text = String::from_utf8_lossy(&line);
        let fields: Vec<&str> = text.trim_end().splitn(7, "\",\"").collect();
        let [_, program, _, operation, path, "SUCCESS", detail] = fields[..] else { continue };
        let detail = detail.trim_end_matches('"').replace("\"\"", "\"");
        let Some(verb) = Verb::of(operation, &detail) else { continue };
        if matches!(program, "System" | "Registry") || program.starts_with("Procmon") || is_noise(path) {
            continue;
        }
        let list = programs.entry(program.to_owned()).or_default();
        let key = (program.to_owned(), path.to_owned());
        if let Some(change) = known.get(&key).and_then(|at| list.get_mut(*at)) {
            match verb {
                Verb::Deleted if change.verb == Verb::Created => change.gone = true,
                Verb::Deleted => change.verb = verb,
                Verb::Created => change.gone = false,
                _ => {}
            }
            continue;
        }
        known.insert(key, list.len());
        list.push(Change { verb, path: path.to_owned(), more: more(verb, &detail), gone: false });
    }
    Ok(describe(events.saturating_sub(1), programs))
}

/// The part of the detail that says what the change was.
fn more(verb: Verb, detail: &str) -> String {
    let behind = |mark: &str| detail.split_once(mark).map(|(_, rest)| rest.trim().to_owned()).unwrap_or_default();
    let text = match verb {
        Verb::Set => behind("Data: "),
        Verb::Renamed => behind("FileName: "),
        Verb::Started => behind("Command line: "),
        _ => String::new(),
    };
    if text.chars().count() > 120 { text.chars().take(120).chain(['…']).collect() } else { text }
}

fn describe(events: usize, programs: HashMap<String, Vec<Change>>) -> String {
    let mut programs: Vec<(String, Vec<Change>, usize)> = programs
        .into_iter()
        .map(|(name, mut changes)| {
            let all = changes.len();
            changes.retain(|c| !c.gone);
            let gone = all - changes.len();
            (name, by_folder(changes), gone)
        })
        .filter(|(_, changes, _)| !changes.is_empty())
        .collect();
    let is_background = |name: &str| BACKGROUND.contains(&name.to_lowercase().as_str());
    programs.sort_by(|a, b| {
        (is_background(&a.0), std::cmp::Reverse(a.1.len()), &a.0).cmp(&(
            is_background(&b.0),
            std::cmp::Reverse(b.1.len()),
            &b.0,
        ))
    });
    let mut lines = vec![format!("{events} events, all in the CSV. What was changed, by program:")];
    if programs.is_empty() {
        lines.push("  nothing".into());
    }
    for (name, changes, gone) in programs.iter().take(PROGRAMS) {
        lines.push(format!("{name}:"));
        for change in changes.iter().take(PER_PROGRAM) {
            let more = match (change.verb, change.more.as_str()) {
                (_, "") => String::new(),
                (Verb::Set, more) => format!(" = {more}"),
                (Verb::Renamed, more) => format!(" to {more}"),
                (_, more) => format!("  {more}"),
            };
            lines.push(format!("  {:<9} {}{more}", change.verb.name(), change.path));
        }
        if changes.len() > PER_PROGRAM {
            lines.push(format!("  … {} more", changes.len() - PER_PROGRAM));
        }
        if *gone > 0 {
            lines.push(format!("  and {gone} made and deleted again"));
        }
    }
    if programs.len() > PROGRAMS {
        let names: Vec<&str> = programs[PROGRAMS..].iter().map(|(name, ..)| name.as_str()).collect();
        lines.push(format!("Also: {}", names.join(", ")));
    }
    lines.join("\n")
}

/// Many new files in one folder become one line, at the place of the first.
fn by_folder(changes: Vec<Change>) -> Vec<Change> {
    let folder = |c: &Change| {
        let is_file = matches!(c.verb, Verb::Created | Verb::Written | Verb::Deleted) && !c.path.starts_with("HK");
        is_file.then(|| c.path.rsplit_once('\\').map(|(folder, _)| (c.verb.name(), folder.to_owned()))).flatten()
    };
    let mut counts = HashMap::new();
    for key in changes.iter().filter_map(folder) {
        *counts.entry(key).or_insert(0usize) += 1;
    }
    let mut kept = Vec::new();
    for mut change in changes {
        if let Some(key) = folder(&change)
            && let Some(count) = counts.get_mut(&key).filter(|count| **count == 0 || **count > SAME_FOLDER)
        {
            if *count == 0 {
                continue;
            }
            change.path = format!("{}\\*", key.1);
            change.more = format!("({count} files)");
            *count = 0;
        }
        kept.push(change);
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    const CSV: &str = r#""Time of Day","Process Name","PID","Operation","Path","Result","Detail"
"1:00:00 PM","svchost.exe","9","RegSetValue","HKLM\Software\Other\A","SUCCESS","Type: REG_DWORD, Length: 4, Data: 1"
"1:00:00 PM","setup.exe","7","CreateFile","C:\App\new.dll","SUCCESS","Disposition: Create, OpenResult: Created"
"1:00:00 PM","setup.exe","7","WriteFile","C:\App\new.dll","SUCCESS","Offset: 0, Length: 10"
"1:00:00 PM","setup.exe","7","CreateFile","C:\App\x.tmp","SUCCESS","Disposition: Create, OpenResult: Created"
"1:00:00 PM","setup.exe","7","SetDispositionInformationEx","C:\App\x.tmp","SUCCESS","Flags: FILE_DISPOSITION_DELETE"
"1:00:00 PM","setup.exe","7","CreateFile","C:\App\old.dll","SUCCESS","Disposition: Open, OpenResult: Opened"
"1:00:00 PM","setup.exe","7","RegSetValue","HKLM\Software\App\Say","SUCCESS","Type: REG_SZ, Length: 4, Data: a ""b"", c"
"1:00:00 PM","setup.exe","7","RegSetValue","HKLM\Software\App\No","ACCESS DENIED","Type: REG_SZ, Length: 4, Data: x"
"1:00:00 PM","setup.exe","7","Process Create","C:\App\app.exe","SUCCESS","PID: 8, Command line: ""C:\App\app.exe"" /first"
"1:00:00 PM","Procmon64.exe","5","WriteFile","C:\x.pml","SUCCESS","Offset: 0, Length: 10"
broken line
"#;

    #[test]
    fn only_changes_are_told() {
        let text = summarize(CSV.as_bytes()).unwrap();
        let expected = r#"11 events, all in the CSV. What was changed, by program:
setup.exe:
  created   C:\App\new.dll
  set       HKLM\Software\App\Say = a "b", c
  started   C:\App\app.exe  "C:\App\app.exe" /first
  and 1 made and deleted again
svchost.exe:
  set       HKLM\Software\Other\A = 1"#;
        assert_eq!(text, expected);
        assert!(summarize(&b""[..]).unwrap().ends_with("nothing"));
    }

    #[test]
    fn many_files_of_a_folder_are_one_line() {
        let line = |path: &str| {
            format!(
                "\"1:00:00 PM\",\"setup.exe\",\"7\",\"CreateFile\",\"{path}\",\"SUCCESS\",\"OpenResult: Created\"\n"
            )
        };
        let mut csv = format!("head\n{}{}", line(r"C:\App"), line(r"C:\App\a.exe"));
        csv.extend((0..9).map(|n| line(&format!(r"C:\App\lang\{n}.lng"))));
        csv += &line(r"C:\App\b.exe");
        let text = summarize(csv.as_bytes()).unwrap();
        let lines: Vec<&str> = text.lines().skip(2).map(str::trim).collect();
        assert_eq!(
            lines,
            [
                r"created   C:\App",
                r"created   C:\App\a.exe",
                r"created   C:\App\lang\*  (9 files)",
                r"created   C:\App\b.exe"
            ]
        );
    }
}
