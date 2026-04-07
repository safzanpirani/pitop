// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Olof Johansson
//
// Pi coding-agent session discovery and JSONL file classification.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::types::{FileIdentity, SessionHeader};

const SESSIONS_DIR: &str = "sessions";
const DEFAULT_AGENT_DIR: &str = ".pi/agent";
const PI_AGENT_DIR_ENV: &str = "PI_CODING_AGENT_DIR";

/// Returns Pi session roots to scan.
///
/// Priority:
/// 1. Explicit override (from CLI)
/// 2. `PI_CODING_AGENT_DIR/sessions`
/// 3. `~/.pi/agent/sessions`
pub fn get_pi_paths(session_dir_override: Option<&Path>) -> Vec<PathBuf> {
    if let Some(dir) = session_dir_override {
        return if dir.is_dir() {
            vec![dir.to_path_buf()]
        } else {
            Vec::new()
        };
    }

    if let Ok(agent_dir) = std::env::var(PI_AGENT_DIR_ENV) {
        let sessions_dir = expand_home(Path::new(agent_dir.trim())).join(SESSIONS_DIR);
        if sessions_dir.is_dir() {
            return vec![sessions_dir];
        }
    }

    if let Some(home) = dirs::home_dir() {
        let default_dir = home.join(DEFAULT_AGENT_DIR).join(SESSIONS_DIR);
        if default_dir.is_dir() {
            return vec![default_dir];
        }
    }

    Vec::new()
}

/// Find all session JSONL files beneath the given Pi session roots.
pub fn glob_session_files(pi_paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for base in pi_paths {
        for entry in WalkDir::new(base)
            .follow_links(true)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if entry.file_type().is_file()
                && entry.path().extension().is_some_and(|ext| ext == "jsonl")
            {
                files.push(entry.into_path());
            }
        }
    }

    // Deterministic ordering matters for Pi because branched/forked sessions can
    // copy historical entries into a later file. Sorting by session filename keeps
    // older timestamped files ahead of newer ones in the common case.
    files.sort_by(|a, b| {
        let a_name = a
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        let b_name = b
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        a_name.cmp(&b_name).then_with(|| a.cmp(b))
    });

    files
}

/// Read only the first line of a Pi session file and parse its session header.
pub fn read_session_header(path: &Path) -> Option<SessionHeader> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut first_line = String::new();
    let bytes = reader.read_line(&mut first_line).ok()?;
    if bytes == 0 {
        return None;
    }

    let header: SessionHeader = serde_json::from_str(first_line.trim()).ok()?;
    if header.entry_type == "session" {
        Some(header)
    } else {
        None
    }
}

/// Extract project cwd from a Pi session file.
/// Falls back to decoding the encoded parent directory name when possible.
pub fn extract_project_from_path(path: &Path) -> String {
    if let Some(header) = read_session_header(path) {
        return header.cwd;
    }

    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|name| name.to_str())
        .and_then(decode_project_dir)
        .unwrap_or_else(|| String::from("unknown"))
}

/// Extract session UUID from a Pi session file.
pub fn extract_session_from_path(path: &Path) -> String {
    if let Some(header) = read_session_header(path) {
        return header.id;
    }

    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Pi currently stores one session per file, with no subagent sidecar files.
pub fn classify_file(path: &Path) -> FileIdentity {
    FileIdentity {
        path: path.to_path_buf(),
        project: extract_project_from_path(path),
        session_id: extract_session_from_path(path),
        subagent_id: None,
    }
}

fn expand_home(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    }
    if let Some(stripped) = raw.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(stripped);
    }
    path.to_path_buf()
}

fn decode_project_dir(encoded: &str) -> Option<String> {
    let stripped = encoded.strip_prefix("--")?.strip_suffix("--")?;
    Some(format!("/{}", stripped.replace('-', "/")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{create_dir_all, remove_dir_all, write};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("pitop-{name}-{nanos}"))
    }

    #[test]
    fn decode_default_pi_project_dir() {
        assert_eq!(
            decode_project_dir("--Users-safzan-Development-projects-pitop--"),
            Some("/Users/safzan/Development/projects/pitop".to_string())
        );
    }

    #[test]
    fn classify_file_prefers_header_metadata() {
        let dir = unique_temp_dir("classify-header");
        create_dir_all(&dir).unwrap();
        let file = dir.join("session.jsonl");
        write(
            &file,
            concat!(
                "{\"type\":\"session\",\"version\":3,\"id\":\"abc-123\",",
                "\"timestamp\":\"2026-04-07T00:00:00.000Z\",",
                "\"cwd\":\"/tmp/demo-project\"}\n"
            ),
        )
        .unwrap();

        let identity = classify_file(&file);
        assert_eq!(identity.project, "/tmp/demo-project");
        assert_eq!(identity.session_id, "abc-123");
        assert!(identity.subagent_id.is_none());

        remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn extract_project_falls_back_to_encoded_parent_dir() {
        let path = PathBuf::from(
            "/Users/test/.pi/agent/sessions/--Users-test-Development-pitop--/2026-04-07_demo.jsonl",
        );
        assert_eq!(
            extract_project_from_path(&path),
            "/Users/test/Development/pitop"
        );
    }
}
