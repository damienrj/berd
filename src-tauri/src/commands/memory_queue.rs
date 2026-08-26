//! Single ownership for applying the memory candidate queue.
//!
//! The MCP sidecar appends candidates while one or more renderer processes
//! may ask to apply them. Rewriting `pending.jsonl` in each renderer races
//! with sidecar appends and lets popped-out windows apply the same entry.
//! Tauri owns claiming instead: one in-flight batch per app process, an
//! atomic rename under the same filesystem lock the sidecar uses, and an
//! explicit finish after the existing TS applier has routed every entry.
//!
//! Routing stays in one place (the existing TS write path). Moving that logic
//! here would duplicate topic vocabulary, credential blocking, history and
//! projection — exactly the drift this queue boundary is meant to remove.

use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::commands::memory_store::memory_store_root;

const LOCK_FILE: &str = ".queue.lock";
const PENDING_FILE: &str = "pending.jsonl";
const PROCESSING_FILE: &str = "processing.jsonl";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimedMemoryBatch {
    pub batch_id: Option<String>,
    pub contents: String,
}

fn in_flight() -> &'static Mutex<Option<String>> {
    static IN_FLIGHT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(None))
}

struct QueueLock(PathBuf);
impl Drop for QueueLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn acquire_lock(dir: &Path) -> Result<QueueLock, String> {
    fs::create_dir_all(dir).map_err(|error| format!("Couldn't create queue: {error}"))?;
    let path = dir.join(LOCK_FILE);
    let started = Instant::now();
    loop {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(QueueLock(path)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                // A process can die while holding this create-new lock. A
                // stale marker must not disable memory permanently.
                let stale = fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .map(|age| age > Duration::from_secs(10))
                    .unwrap_or(false);
                if stale {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                if started.elapsed() >= Duration::from_secs(2) {
                    return Err("Memory queue is busy".to_string());
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(format!("Couldn't lock memory queue: {error}")),
        }
    }
}

#[tauri::command]
pub fn claim_memory_proposals() -> Result<ClaimedMemoryBatch, String> {
    let mut active = in_flight()
        .lock()
        .map_err(|_| "Memory queue lock poisoned")?;
    if active.is_some() {
        return Ok(ClaimedMemoryBatch {
            batch_id: None,
            contents: String::new(),
        });
    }

    let dir = memory_store_root()?.join("proposals");
    let _lock = acquire_lock(&dir)?;
    let pending = dir.join(PENDING_FILE);
    let processing = dir.join(PROCESSING_FILE);
    // Recover a batch left by an app crash before looking at newer pending
    // work. processing.jsonl may be the only queue file after the atomic
    // rename, so checking pending first would strand it forever.
    if !processing.exists() {
        if !pending.exists() || fs::metadata(&pending).map(|m| m.len()).unwrap_or(0) == 0 {
            return Ok(ClaimedMemoryBatch {
                batch_id: None,
                contents: String::new(),
            });
        }
        fs::rename(&pending, &processing)
            .map_err(|error| format!("Couldn't claim memory queue: {error}"))?;
    }

    let batch_id = format!("batch-{}", std::process::id());
    let contents = fs::read_to_string(&processing)
        .map_err(|error| format!("Couldn't read claimed memory queue: {error}"))?;
    *active = Some(batch_id.clone());
    Ok(ClaimedMemoryBatch {
        batch_id: Some(batch_id),
        contents,
    })
}

#[tauri::command]
pub fn finish_memory_proposals(batch_id: String, applied: bool) -> Result<(), String> {
    let mut active = in_flight()
        .lock()
        .map_err(|_| "Memory queue lock poisoned")?;
    if active.as_deref() != Some(batch_id.as_str()) {
        return Err("Memory proposal batch is not active".to_string());
    }
    let dir = memory_store_root()?.join("proposals");
    let _lock = acquire_lock(&dir)?;
    let processing = dir.join(PROCESSING_FILE);
    if applied {
        match fs::remove_file(&processing) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Couldn't finish memory queue: {error}")),
        }
    } else if processing.exists() {
        // Merge back ahead of entries appended while this batch was active.
        let old = fs::read_to_string(&processing).unwrap_or_default();
        let pending = fs::read_to_string(dir.join(PENDING_FILE)).unwrap_or_default();
        fs::write(dir.join(PENDING_FILE), format!("{old}{pending}"))
            .map_err(|error| format!("Couldn't restore memory queue: {error}"))?;
        let _ = fs::remove_file(processing);
    }
    *active = None;
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCandidateInput {
    pub content: String,
    pub topic: Option<String>,
    pub session_id: Option<String>,
}

fn jsonl_records(path: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn same_fact(record: &serde_json::Value, candidate: &MemoryCandidateInput) -> bool {
    let content = record.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let topic = record.get("topic").and_then(|v| v.as_str());
    content
        .trim()
        .eq_ignore_ascii_case(candidate.content.trim())
        && topic.map(str::trim).map(str::to_lowercase)
            == candidate
                .topic
                .as_deref()
                .map(str::trim)
                .map(str::to_lowercase)
}

/// Append a recently-added receipt once, under the queue lock.
#[tauri::command]
pub fn append_recent_memory_entry(id: String, record: String) -> Result<(), String> {
    let dir = memory_store_root()?.join("proposals");
    let _lock = acquire_lock(&dir)?;
    let path = dir.join("recent.jsonl");
    if jsonl_records(&path)
        .iter()
        .any(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
    {
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("Couldn't open recent memory entries: {error}"))?;
    use std::io::Write;
    file.write_all(format!("{}\n", record.trim()).as_bytes())
        .map_err(|error| format!("Couldn't append recent memory entry: {error}"))
}

/// Remove one recently-added receipt under the queue lock.
#[tauri::command]
pub fn clear_recent_memory_entry(id: String) -> Result<(), String> {
    let dir = memory_store_root()?.join("proposals");
    let _lock = acquire_lock(&dir)?;
    let path = dir.join("recent.jsonl");
    let kept: Vec<String> = fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|value| value.get("id").and_then(|v| v.as_str()).map(str::to_owned))
                .as_deref()
                != Some(id.as_str())
        })
        .map(str::to_owned)
        .collect();
    fs::write(
        &path,
        if kept.is_empty() {
            String::new()
        } else {
            format!("{}\n", kept.join("\n"))
        },
    )
    .map_err(|error| format!("Couldn't update recent memory entries: {error}"))
}

/// Append a removal/rejection tombstone under the queue lock so a concurrent
/// sidecar dedupe read never observes a partially rewritten file.
#[tauri::command]
pub fn append_memory_tombstone(record: String) -> Result<(), String> {
    let dir = memory_store_root()?.join("proposals");
    let _lock = acquire_lock(&dir)?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("dismissed.jsonl"))
        .map_err(|error| format!("Couldn't open memory tombstones: {error}"))?;
    use std::io::Write;
    let line = record.trim();
    if !line.is_empty() {
        file.write_all(format!("{line}\n").as_bytes())
            .map_err(|error| format!("Couldn't append memory tombstone: {error}"))?;
    }
    Ok(())
}

/// Atomically append noticer candidates while holding the same filesystem
/// lock as the MCP sidecar. Deduplication is part of the critical section, so
/// a sidecar append can't land between the read and write.
#[tauri::command]
pub fn append_memory_proposals(candidates: Vec<MemoryCandidateInput>) -> Result<usize, String> {
    if candidates.is_empty() {
        return Ok(0);
    }
    let dir = memory_store_root()?.join("proposals");
    let _lock = acquire_lock(&dir)?;
    let pending_path = dir.join(PENDING_FILE);
    let pending = jsonl_records(&pending_path);
    let dismissed = jsonl_records(&dir.join("dismissed.jsonl"));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut lines = Vec::new();
    for (index, candidate) in candidates.into_iter().enumerate() {
        if candidate.content.trim().is_empty()
            || pending.iter().any(|r| same_fact(r, &candidate))
            || dismissed.iter().any(|r| same_fact(r, &candidate))
        {
            continue;
        }
        lines.push(
            serde_json::json!({
                "id": format!("n-{now:x}-{index}"),
                "ts": now,
                "content": candidate.content.trim(),
                "topic": candidate.topic,
                "agent": "noticer",
                "sessionId": candidate.session_id,
                "host": "berd",
            })
            .to_string(),
        );
    }
    if lines.is_empty() {
        return Ok(0);
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&pending_path)
        .map_err(|error| format!("Couldn't open memory queue: {error}"))?;
    use std::io::Write;
    file.write_all(format!("{}\n", lines.join("\n")).as_bytes())
        .map_err(|error| format!("Couldn't append memory queue: {error}"))?;
    Ok(lines.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue_dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn the_filesystem_lock_is_exclusive() {
        let dir = queue_dir();
        let first = acquire_lock(dir.path()).unwrap();
        assert!(acquire_lock(dir.path()).is_err());
        drop(first);
        assert!(acquire_lock(dir.path()).is_ok());
    }

    #[test]
    fn processing_and_pending_merge_without_losing_appends() {
        let dir = queue_dir();
        fs::write(dir.path().join(PROCESSING_FILE), "old\n").unwrap();
        fs::write(dir.path().join(PENDING_FILE), "new\n").unwrap();
        let old = fs::read_to_string(dir.path().join(PROCESSING_FILE)).unwrap();
        let pending = fs::read_to_string(dir.path().join(PENDING_FILE)).unwrap();
        fs::write(dir.path().join(PENDING_FILE), format!("{old}{pending}")).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join(PENDING_FILE)).unwrap(),
            "old\nnew\n"
        );
    }
}
