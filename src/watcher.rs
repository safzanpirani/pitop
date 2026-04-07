// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Olof Johansson
//
// File system watcher and incremental Pi session JSONL reader.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use chrono::{DateTime, Utc};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rustc_hash::FxHashSet;

use crate::discovery::{classify_file, glob_session_files};
use crate::types::{FileIdentity, RawSessionEntry, TokenEntry, WatchEvent};

/// Tracks read position and dedup state for a single JSONL file.
struct FileState {
    identity: FileIdentity,
    byte_offset: u64,
    seen_hashes: FxHashSet<String>,
}

/// Initial tail-read size (512 KB).
const INITIAL_TAIL_BYTES: u64 = 512 * 1024;

/// Parse a single Pi session JSONL line into a TokenEntry if it is an assistant
/// message with usage information.
fn parse_line(line: &str, identity: &FileIdentity) -> Option<TokenEntry> {
    if !line.contains("\"role\":\"assistant\"") || !line.contains("\"usage\"") {
        return None;
    }

    let entry: RawSessionEntry = serde_json::from_str(line).ok()?;
    if entry.entry_type != "message" {
        return None;
    }

    let message = entry.message.as_ref()?;
    if message.role != "assistant" {
        return None;
    }

    let usage = message.usage.as_ref()?;

    let timestamp = message
        .timestamp
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .or_else(|| {
            entry
                .timestamp
                .as_deref()
                .and_then(|ts| ts.parse::<DateTime<Utc>>().ok())
        })?;

    let model = match (message.provider.as_deref(), message.model.as_deref()) {
        (Some(provider), Some(model)) if !provider.is_empty() => format!("{provider}/{model}"),
        (_, Some(model)) => model.to_string(),
        _ => String::from("unknown"),
    };

    let cost = usage.cost.as_ref().map(|c| c.total).unwrap_or(0.0);
    let entry_id = entry.id.as_deref().unwrap_or("unknown-entry");
    let provider = message.provider.as_deref().unwrap_or("unknown");
    let model_id = message.model.as_deref().unwrap_or("unknown");
    let dedup_key = format!(
        "{entry_id}:{}:{provider}:{model_id}:{}:{}:{}:{}:{cost:.12}",
        timestamp.timestamp_millis(),
        usage.input,
        usage.output,
        usage.cache_read,
        usage.cache_write,
    );

    Some(TokenEntry {
        timestamp,
        project: identity.project.clone(),
        session_id: identity.session_id.clone(),
        subagent_id: identity.subagent_id.clone(),
        model,
        input_tokens: usage.input,
        output_tokens: usage.output,
        cache_write_tokens: usage.cache_write,
        cache_read_tokens: usage.cache_read,
        cost,
        dedup_key,
    })
}

/// Read new lines from a file starting at the given byte offset.
fn read_incremental(state: &mut FileState, global_seen: &mut FxHashSet<String>) -> Vec<TokenEntry> {
    let mut entries = Vec::new();

    let file = match File::open(&state.identity.path) {
        Ok(f) => f,
        Err(_) => return entries,
    };

    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len <= state.byte_offset {
        // File hasn't grown (or was truncated)
        if file_len < state.byte_offset {
            state.byte_offset = 0; // Reset on truncation
        }
        return entries;
    }

    let mut reader = BufReader::new(file);
    if reader.seek(SeekFrom::Start(state.byte_offset)).is_err() {
        return entries;
    }

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(entry) = parse_line(line.trim(), &state.identity) {
                    let key = entry.dedup_key.clone();
                    let is_new_for_file = state.seen_hashes.insert(key.clone());
                    let is_new_globally = global_seen.insert(key);
                    if is_new_for_file && is_new_globally {
                        entries.push(entry);
                    }
                }
            }
            Err(_) => break,
        }
    }

    state.byte_offset = reader.stream_position().unwrap_or(file_len);
    entries
}

/// Tail-read a file from near the end to find recent entries.
/// Returns entries and the final byte offset.
fn tail_read_file(
    path: &Path,
    identity: &FileIdentity,
    cutoff: DateTime<Utc>,
    global_seen: &mut FxHashSet<String>,
) -> (Vec<TokenEntry>, u64) {
    let mut entries = Vec::new();

    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return (entries, 0),
    };

    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len == 0 {
        return (entries, 0);
    }

    // Try progressively larger tails to find enough data.
    let mut tail_bytes = INITIAL_TAIL_BYTES;
    for _ in 0..4 {
        entries.clear();

        let start_offset = file_len.saturating_sub(tail_bytes);
        let mut reader = BufReader::new(match File::open(path) {
            Ok(f) => f,
            Err(_) => return (entries, file_len),
        });

        if reader.seek(SeekFrom::Start(start_offset)).is_err() {
            return (entries, file_len);
        }

        // If we didn't start at the beginning, skip the first partial line.
        if start_offset > 0 {
            let mut discard = String::new();
            let _ = reader.read_line(&mut discard);
        }

        let mut line = String::new();
        let mut earliest_in_range: Option<DateTime<Utc>> = None;

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Some(entry) = parse_line(line.trim(), identity)
                        && entry.timestamp >= cutoff
                    {
                        if earliest_in_range.is_none_or(|t| entry.timestamp < t) {
                            earliest_in_range = Some(entry.timestamp);
                        }

                        let key = entry.dedup_key.clone();
                        if global_seen.insert(key) {
                            entries.push(entry);
                        }
                    }
                }
                Err(_) => break,
            }
        }

        // If we started at the beginning or found entries not at the boundary, we have enough.
        if start_offset == 0 {
            break;
        }

        // If all entries we found are within range and the earliest is right at the
        // cutoff boundary, we might be missing older in-range entries — try a larger tail.
        if earliest_in_range.is_some_and(|t| t <= cutoff + chrono::Duration::seconds(10))
            && tail_bytes < file_len
        {
            tail_bytes *= 2;
            continue;
        }

        break;
    }

    (entries, file_len)
}

/// Scan all existing Pi session JSONL files for entries within the retention window,
/// then start watching for changes. Returns (initial_entries, event_receiver).
pub fn start(
    pi_paths: Vec<PathBuf>,
    retention_secs: i64,
) -> (Vec<TokenEntry>, mpsc::Receiver<WatchEvent>) {
    let files = glob_session_files(&pi_paths);
    let mut all_entries = Vec::new();
    let mut file_states: HashMap<PathBuf, FileState> = HashMap::new();
    let mut global_seen = FxHashSet::default();

    let cutoff = Utc::now() - chrono::Duration::seconds(retention_secs);

    for path in &files {
        let identity = classify_file(path);
        let (entries, offset) = tail_read_file(path, &identity, cutoff, &mut global_seen);

        let mut file_seen = FxHashSet::default();
        for entry in &entries {
            file_seen.insert(entry.dedup_key.clone());
        }

        all_entries.extend(entries);
        file_states.insert(
            path.clone(),
            FileState {
                identity,
                byte_offset: offset,
                seen_hashes: file_seen,
            },
        );
    }

    let rx = spawn_watcher(pi_paths, file_states, global_seen, retention_secs);
    (all_entries, rx)
}

/// Spawn the file watcher thread. Returns a receiver for WatchEvents.
fn spawn_watcher(
    pi_paths: Vec<PathBuf>,
    mut file_states: HashMap<PathBuf, FileState>,
    mut global_seen: FxHashSet<String>,
    retention_secs: i64,
) -> mpsc::Receiver<WatchEvent> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let (notify_tx, notify_rx) = std::sync::mpsc::channel();

        let mut watcher = match RecommendedWatcher::new(notify_tx, Config::default()) {
            Ok(w) => w,
            Err(e) => {
                let _ = tx.send(WatchEvent::Error(format!("Failed to create watcher: {e}")));
                return;
            }
        };

        for dir in &pi_paths {
            if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
                let _ = tx.send(WatchEvent::Error(format!(
                    "Failed to watch {}: {e}",
                    dir.display()
                )));
            }
        }

        for event in notify_rx {
            let event = match event {
                Ok(e) => e,
                Err(e) => {
                    let _ = tx.send(WatchEvent::Error(format!("Watch error: {e}")));
                    continue;
                }
            };

            match event.kind {
                EventKind::Modify(_) | EventKind::Create(_) => {
                    for path in &event.paths {
                        if path.extension().is_some_and(|e| e == "jsonl") {
                            let entries = if let Some(state) = file_states.get_mut(path) {
                                read_incremental(state, &mut global_seen)
                            } else {
                                let identity = classify_file(path);
                                let cutoff = Utc::now() - chrono::Duration::seconds(retention_secs);
                                let (entries, offset) =
                                    tail_read_file(path, &identity, cutoff, &mut global_seen);

                                let mut state = FileState {
                                    identity,
                                    byte_offset: offset,
                                    seen_hashes: FxHashSet::default(),
                                };
                                for entry in &entries {
                                    state.seen_hashes.insert(entry.dedup_key.clone());
                                }
                                file_states.insert(path.clone(), state);
                                entries
                            };

                            if !entries.is_empty()
                                && tx.send(WatchEvent::NewEntries(entries)).is_err()
                            {
                                return; // Main thread disconnected
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    });

    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{create_dir_all, remove_dir_all, write};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn identity(project: &str, session_id: &str) -> FileIdentity {
        FileIdentity {
            path: PathBuf::from(format!("/tmp/{session_id}.jsonl")),
            project: project.to_string(),
            session_id: session_id.to_string(),
            subagent_id: None,
        }
    }

    fn assistant_line(entry_id: &str, ts: i64, top_ts: &str) -> String {
        [
            r#"{"type":"message","id":""#,
            entry_id,
            r#"","parentId":null,"timestamp":""#,
            top_ts,
            r#"","message":{"role":"assistant","content":[],"provider":"openai-codex","model":"gpt-5.3-codex","usage":{"input":100,"output":25,"cacheRead":10,"cacheWrite":5,"cost":{"total":0.123}},"timestamp":"#,
            &ts.to_string(),
            r#"}}"#,
        ]
        .concat()
    }

    fn unique_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("pitop-{name}-{nanos}"))
    }

    #[test]
    fn parse_line_extracts_pi_assistant_usage() {
        let line = assistant_line("abc12345", 1_772_037_705_751, "2026-02-25T16:41:45.754Z");
        let entry = parse_line(&line, &identity("/tmp/demo", "session-a")).unwrap();

        assert_eq!(entry.project, "/tmp/demo");
        assert_eq!(entry.session_id, "session-a");
        assert_eq!(entry.model, "openai-codex/gpt-5.3-codex");
        assert_eq!(entry.input_tokens, 100);
        assert_eq!(entry.output_tokens, 25);
        assert_eq!(entry.cache_read_tokens, 10);
        assert_eq!(entry.cache_write_tokens, 5);
        assert!((entry.cost - 0.123).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_line_dedup_key_is_independent_of_file_identity() {
        let line = assistant_line("same-entry", 1_772_037_705_751, "2026-02-25T16:41:45.754Z");
        let a = parse_line(&line, &identity("/tmp/project-a", "session-a")).unwrap();
        let b = parse_line(&line, &identity("/tmp/project-b", "session-b")).unwrap();

        assert_eq!(a.dedup_key, b.dedup_key);
    }

    #[test]
    fn tail_read_file_dedups_copied_history_across_sessions() {
        let dir = unique_temp_dir("tail-read-dedup");
        create_dir_all(&dir).unwrap();

        let session_a = dir.join("a.jsonl");
        let session_b = dir.join("b.jsonl");
        let copied_line = assistant_line(
            "shared-entry",
            1_800_000_000_000,
            "2026-04-07T00:00:00.000Z",
        );

        write(
            &session_a,
            [
                r#"{"type":"session","version":3,"id":"sess-a","timestamp":"2026-04-07T00:00:00.000Z","cwd":"/tmp/project"}
"#,
                copied_line.as_str(),
                "\n",
            ]
            .concat(),
        )
        .unwrap();

        write(
            &session_b,
            [
                r#"{"type":"session","version":3,"id":"sess-b","timestamp":"2026-04-07T00:00:00.000Z","cwd":"/tmp/project","parentSession":"/tmp/a.jsonl"}
"#,
                copied_line.as_str(),
                "\n",
            ]
            .concat(),
        )
        .unwrap();

        let cutoff = Utc::now() - chrono::Duration::days(3650);
        let mut global_seen = FxHashSet::default();

        let identity_a = FileIdentity {
            path: session_a.clone(),
            project: "/tmp/project".into(),
            session_id: "sess-a".into(),
            subagent_id: None,
        };
        let identity_b = FileIdentity {
            path: session_b.clone(),
            project: "/tmp/project".into(),
            session_id: "sess-b".into(),
            subagent_id: None,
        };

        let (entries_a, _) = tail_read_file(&session_a, &identity_a, cutoff, &mut global_seen);
        let (entries_b, _) = tail_read_file(&session_b, &identity_b, cutoff, &mut global_seen);

        assert_eq!(entries_a.len(), 1);
        assert!(entries_b.is_empty());

        remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tail_read_file_ignores_old_entries_outside_cutoff() {
        let dir = unique_temp_dir("tail-read-cutoff");
        create_dir_all(&dir).unwrap();

        let session = dir.join("old.jsonl");
        let old_line = assistant_line("old-entry", 1_600_000_000_000, "2020-09-13T12:26:40.000Z");

        write(
            &session,
            [
                r#"{"type":"session","version":3,"id":"sess-old","timestamp":"2020-09-13T12:26:40.000Z","cwd":"/tmp/project"}
"#,
                old_line.as_str(),
                "\n",
            ]
            .concat(),
        )
        .unwrap();

        let cutoff = Utc::now() - chrono::Duration::hours(24);
        let mut global_seen = FxHashSet::default();
        let identity = FileIdentity {
            path: session.clone(),
            project: "/tmp/project".into(),
            session_id: "sess-old".into(),
            subagent_id: None,
        };

        let (entries, _) = tail_read_file(&session, &identity, cutoff, &mut global_seen);
        assert!(entries.is_empty());

        remove_dir_all(&dir).unwrap();
    }
}
