//! One folder per use of a VM: every action as a line in `actions.jsonl`, the screenshots,
//! and output that was too long for an answer.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::Result;
use serde_json::{Value, json};

use crate::guest::tail;

const KEEP: usize = 20;

pub struct RunLog {
    pub dir: PathBuf,
    files: AtomicU32,
}

impl RunLog {
    pub fn create(vm: &str) -> Result<Self> {
        let parent = crate::state_dir().join("runs").join(vm);
        let dir = parent.join(chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string());
        std::fs::create_dir_all(&dir)?;
        prune(&parent);
        Ok(Self { dir, files: AtomicU32::new(0) })
    }

    pub fn reopen(dir: PathBuf) -> Self {
        let files = std::fs::read_dir(&dir).map(|d| d.count() as u32).unwrap_or(0);
        Self { dir, files: AtomicU32::new(files) }
    }

    pub fn record(&self, session: &str, tool: &str, args: &Value, answer: &str, failed: bool, ms: u128) {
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
            let _ = writeln!(file, "{line}");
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

/// Removes the oldest runs. The names sort by time.
fn prune(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else { return };
    let mut runs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    runs.sort();
    for old in runs.iter().take(runs.len().saturating_sub(KEEP)) {
        let _ = std::fs::remove_dir_all(old);
    }
}
