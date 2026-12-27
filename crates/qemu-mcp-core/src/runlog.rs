//! One folder per use of a VM: every action as a line in `actions.jsonl`, the screenshots,
//! and output that was too long for an answer.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::guest::tail;

const KEEP: usize = 20;
/// A file that was written into the guest is not worth a second copy in the log.
const LONGEST: usize = 4000;

pub struct RunLog {
    pub dir: PathBuf,
    files: AtomicU32,
}

impl RunLog {
    pub fn create(vm: &str) -> Result<Self> {
        let parent = crate::state_dir().join("runs").join(vm);
        crate::private_dir(&parent).with_context(|| format!("cannot create {}", parent.display()))?;
        let name = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
        // Two uses within a second are two runs.
        let mut dir = parent.join(&name);
        let mut number = 1;
        while let Err(e) = std::fs::create_dir(&dir) {
            if e.kind() != ErrorKind::AlreadyExists {
                return Err(e).with_context(|| format!("cannot create {}", dir.display()));
            }
            number += 1;
            dir = parent.join(format!("{name}_{number:02}"));
        }
        prune(&parent, &dir);
        Ok(Self { dir, files: AtomicU32::new(0) })
    }

    pub fn reopen(dir: PathBuf) -> Self {
        let files = std::fs::read_dir(&dir).map(|d| d.count() as u32).unwrap_or(0);
        Self { dir, files: AtomicU32::new(files) }
    }

    pub fn record(&self, session: &str, tool: &str, args: &Value, answer: &str, failed: bool, ms: u128) {
        let mut args = args.clone();
        cut(&mut args);
        let line = json!({
            "time": chrono::Local::now().to_rfc3339(),
            "session": session,
            "tool": tool,
            "args": args,
            "failed": failed,
            "ms": ms as u64,
            "answer": tail(answer, 2000),
        });
        let file = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("actions.jsonl"));
        if let Ok(mut file) = file {
            // In one piece, because several calls can end at the same time.
            let _ = file.write_all(format!("{line}\n").as_bytes());
        }
    }

    /// Writes a numbered file and returns its path.
    pub fn keep(&self, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let number = self.files.fetch_add(1, Ordering::Relaxed) + 1;
        let path = self.dir.join(format!("{number:04}-{name}"));
        std::fs::write(&path, bytes)?;
        Ok(path)
    }
}

fn cut(value: &mut Value) {
    match value {
        Value::String(text) if text.len() > LONGEST => {
            let size = text.len();
            text.truncate(text.floor_char_boundary(LONGEST));
            text.push_str(&format!("[… {size} bytes]"));
        }
        Value::Array(list) => list.iter_mut().for_each(cut),
        Value::Object(map) => map.values_mut().for_each(cut),
        _ => {}
    }
}

/// Removes the oldest runs beside the present one. The names sort by time.
fn prune(parent: &Path, present: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else { return };
    // Only folders that look like one of ours.
    let is_run = |path: &PathBuf| {
        let name = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.get(..19));
        path.is_dir()
            && path != present
            && name.is_some_and(|n| chrono::NaiveDateTime::parse_from_str(n, "%Y-%m-%d_%H-%M-%S").is_ok())
    };
    let mut runs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(is_run).collect();
    runs.sort();
    for old in runs.iter().take(runs.len().saturating_sub(KEEP - 1)) {
        let _ = std::fs::remove_dir_all(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_have_folders_of_their_own_and_only_old_ones_go() {
        let parent = crate::state_dir().join("runs/pruned");
        for name in ["notes", "2020-01-01_00-00-00"] {
            std::fs::create_dir_all(parent.join(name)).unwrap();
        }
        let runs: Vec<RunLog> = (0..KEEP + 2).map(|_| RunLog::create("pruned").unwrap()).collect();
        let last = &runs[KEEP + 1].dir;
        assert!(last.is_dir() && *last != runs[KEEP].dir);
        assert!(parent.join("notes").is_dir() && !parent.join("2020-01-01_00-00-00").exists());
        assert_eq!(std::fs::read_dir(parent).unwrap().count(), KEEP + 1);
    }

    #[test]
    fn long_arguments_are_cut() {
        let log = RunLog::create("cut").unwrap();
        log.record("s", "file_write", &json!({ "path": "a", "parts": ["ä".repeat(5000)] }), "ok", false, 3);
        let text = std::fs::read_to_string(log.dir.join("actions.jsonl")).unwrap();
        let line: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(line["args"]["path"], "a");
        assert!(line["args"]["parts"][0].as_str().unwrap().ends_with("[… 10000 bytes]") && text.len() < 5000);
    }
}
