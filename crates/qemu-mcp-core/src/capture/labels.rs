//! Labels beside a recording, in the format of usb-rea: `<capture>.actions.json`, a list of
//! `{label, start, end}` in seconds since 1970. An action without an end lasts until the
//! next one. Labels that start with "seen" are observations and do not end an action.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Label {
    label: String,
    start: f64,
    end: Option<f64>,
}

pub fn path(capture: &Path) -> PathBuf {
    let mut name = capture.as_os_str().to_owned();
    name.push(".actions.json");
    PathBuf::from(name)
}

pub fn append(capture: &Path, label: &str, at: f64) -> Result<()> {
    let path = path(capture);
    let mut labels: Vec<Label> = match std::fs::read(&path) {
        Ok(text) => serde_json::from_slice(&text)?,
        Err(_) => Vec::new(),
    };
    let seen = label.trim_start().to_lowercase().starts_with("seen ");
    if !seen {
        for old in labels.iter_mut().filter(|l| l.end.is_none()) {
            old.end = Some(at);
        }
    }
    labels.push(Label { label: label.to_owned(), start: at, end: seen.then_some(at) });
    std::fs::write(&path, serde_json::to_vec_pretty(&labels)?)?;
    Ok(())
}

/// When the labels were set, by a clock that is `offset` minutes ahead of UTC. The CSV of
/// Process Monitor has no other times.
pub fn in_guest_time(capture: &Path, offset: i32) -> String {
    let labels: Vec<Label> =
        std::fs::read(path(capture)).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default();
    let list: Vec<String> = labels
        .iter()
        .filter_map(|l| {
            let time = chrono::DateTime::from_timestamp_millis((l.start * 1000.0) as i64)?;
            let time = time + chrono::Duration::minutes(offset.into());
            Some(format!("\"{}\" {}", l.label, time.format("%-I:%M:%S %p")))
        })
        .collect();
    if list.is_empty() { String::new() } else { format!("Labels in the time of the CSV: {}", list.join(", ")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_action_ends_where_the_next_begins() {
        let dir = std::env::temp_dir().join(format!("qemu-mcp-labels-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let capture = dir.join("a.pcap");
        append(&capture, "vibration 40%", 10.0).unwrap();
        append(&capture, "seen level 40", 11.0).unwrap();
        append(&capture, "vibration 50%", 12.5).unwrap();
        let labels: Vec<Label> = serde_json::from_slice(&std::fs::read(path(&capture)).unwrap()).unwrap();
        let ends: Vec<Option<f64>> = labels.iter().map(|l| l.end).collect();
        assert_eq!(ends, [Some(12.5), Some(11.0), None]);
        let times = in_guest_time(&capture, -480);
        assert!(times.contains("\"vibration 50%\" 4:00:12 PM"), "{times}");
        assert!(path(&capture).ends_with("a.pcap.actions.json"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
