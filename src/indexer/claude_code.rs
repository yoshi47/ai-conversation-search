use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;

use crate::error::Result;
use crate::schema::{init_schema, FTS_SYNC_TRIGGERS};
use crate::summarization;

use super::{ConversationMeta, Message};

/// Encoded tail of `<home>/.claude-mem/observer-sessions`, the cwd claude-mem's observer
/// runs from. Claude Code builds project directory names by replacing `/` and `.` with
/// `-`, so only the tail is stable across machines and profiles.
///
/// The encoding is lossy -- a real project at `~/claude-mem/observer-sessions` collapses
/// to the same name and would be skipped by this check alone. The per-transcript marker
/// check in `do_index_conversation` is what stops that from being permanent.
const OBSERVER_PROJECT_DIR_SUFFIX: &str = "-claude-mem-observer-sessions";

/// One line of `prune-observer --dry-run` output.
///
/// Named fields rather than a tuple: this is what a human reads to spot a false positive
/// before an irreversible delete, and with three `String`s a reordered SELECT would compile
/// and silently mislabel the preview.
pub struct ObserverSessionSample {
    pub session_id: String,
    pub project_path: String,
    pub first_message_at: String,
}

/// Whether claude-mem observer transcripts should be indexed anyway.
///
/// Escape hatch for restoring transcripts that were skipped; see `index --force`, which
/// is also needed because skipped files record their mtime and would otherwise be
/// considered up to date.
fn observer_indexing_enabled() -> bool {
    std::env::var("CONVERSATION_SEARCH_INDEX_OBSERVER")
        .ok()
        .and_then(|raw| parse_env_flag(&raw))
        .unwrap_or(false)
}

/// Warn once, in the foreground, if the observer escape hatch was set to a value that is
/// not understood.
///
/// Separate from `observer_indexing_enabled` because that runs inside the detached indexer
/// `search` spawns, whose stderr is `/dev/null` -- a warning raised there never reaches the
/// person who set the variable, which is exactly the "it does not work and nothing says
/// why" failure being guarded against. Call this from the parent process instead.
pub fn warn_on_unrecognised_observer_flag() {
    let Ok(raw) = std::env::var("CONVERSATION_SEARCH_INDEX_OBSERVER") else {
        return;
    };
    if parse_env_flag(&raw).is_none() {
        eprintln!(
            "Warning: CONVERSATION_SEARCH_INDEX_OBSERVER='{}' is not a recognised boolean \
             (use 1/true/yes/on or 0/false/no/off); treating it as off.",
            raw
        );
    }
}

/// Parse a boolean environment variable, or `None` if the value is not recognised.
///
/// An empty value counts as off rather than unrecognised: `VAR= cmd` is a normal way to
/// disable one inline, and warning about it would be noise.
fn parse_env_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "" | "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn is_observer_project_dir_name(dir_name: &str) -> bool {
    dir_name.ends_with(OBSERVER_PROJECT_DIR_SUFFIX)
}

/// Sessions already in the index whose earliest user message carries the observer marker.
///
/// The stored-row counterpart of `summarization::is_observer_conversation`. The two agree
/// on "first user message only" but not on how "first" is decided: this orders by
/// timestamp, the Rust check takes transcript order. `message_uuid` breaks timestamp ties
/// so at least the choice is stable rather than left to the query planner.
///
/// On a transcript that is not timestamp-sorted -- resumed sessions, sidechains -- the two
/// therefore reach different answers, in both directions. Confirmed by
/// `test_observer_detectors_diverge_marker_earliest_by_timestamp_only`: a session whose
/// earliest-by-timestamp user message carries the marker while its transcript-first one
/// does not gets indexed as ordinary and then deleted here. Aligning them needs an
/// insertion-order column and a backfill, so the divergence is pinned by tests rather than
/// papered over; treat any change to either detector as a change to both.
///
/// Restricted to `claude_code` because observer transcripts are a claude-mem artifact and
/// this SQL drives an irreversible delete; OpenCode and Codex sessions have no business
/// being in range.
///
/// The marker is matched anywhere in that message rather than anchored: real observer
/// transcripts open with a preamble, and anchoring drops the match rate to zero
/// (measured against a full index: 21,888 sessions matched, 0 anchored).
const OBSERVER_SESSION_SELECT_SQL: &str = "
    SELECT session_id FROM (
        SELECT m.session_id, m.full_content,
               ROW_NUMBER() OVER (
                   PARTITION BY m.session_id ORDER BY m.timestamp ASC, m.message_uuid ASC
               ) AS rn
        FROM messages m
        JOIN conversations c ON c.session_id = m.session_id
        WHERE m.message_type = 'user'
          AND COALESCE(c.source, 'claude_code') = 'claude_code'
    ) WHERE rn = 1 AND full_content LIKE '%<observed_from_primary_session>%'";

/// Mark a transcript as processed at `mtime` so later runs can skip re-parsing it.
///
/// Takes a `&Connection` so it serves both the in-transaction call sites (a
/// `Transaction` derefs to one) and the pre-transaction skip paths. A missing mtime is
/// not an error: the file is simply re-examined next run.
fn record_sync_state(conn: &Connection, file_path: &Path, mtime: Option<f64>) -> Result<()> {
    if let Some(mtime) = mtime {
        conn.execute(
            "INSERT OR REPLACE INTO claude_code_sync_state (file_path, mtime) VALUES (?, ?)",
            rusqlite::params![file_path.to_string_lossy().as_ref(), mtime],
        )?;
    }
    Ok(())
}

impl ConversationIndexer {
    /// Fill `model` on rows indexed before model tracking existed.
    ///
    /// Only touches rows whose model IS NULL, so re-running after new messages
    /// arrive never overwrites a recorded model. Returns the number of rows
    /// updated. Takes the parsed transcript (the authority) rather than
    /// re-querying distinct models from the DB.
    fn backfill_models(
        tx: &rusqlite::Transaction<'_>,
        _session_id: &str,
        messages: &[super::Message],
    ) -> Result<usize> {
        let mut updated = 0usize;
        for message in messages {
            if let Some(model) = message.model.as_deref() {
                let n = tx.execute(
                    "UPDATE messages SET model = ? WHERE message_uuid = ? AND model IS NULL",
                    rusqlite::params![model, message.uuid],
                )?;
                updated += n;
            }
        }
        Ok(updated)
    }
}

/// JSONL message entry.
#[derive(Debug, Deserialize)]
struct JsonlEntry {
    uuid: Option<String>,
    #[serde(rename = "parentUuid")]
    parent_uuid: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    timestamp: Option<String>,
    #[serde(rename = "type")]
    entry_type: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    /// Where this transcript came from. Claude Code sets `cli`/`sdk-*`; OpenCode's
    /// claude-agent provider sets `opencode`, which makes the file a duplicate of
    /// the OpenCode session and not a conversation of its own.
    entrypoint: Option<String>,
    message: Option<serde_json::Value>,
    summary: Option<String>,
    #[serde(rename = "leafUuid")]
    leaf_uuid: Option<String>,
    #[serde(rename = "customTitle")]
    custom_title: Option<String>,
    origin: Option<EntryOrigin>,
}

/// Claude Code's own classification of where a `user` entry came from.
///
/// Agent completion notices arrive as ordinary `type: "user"` entries. Keyed on this rather
/// than the sibling `promptSource` field, which is absent on some notification entries.
#[derive(Debug, Deserialize)]
struct EntryOrigin {
    kind: Option<String>,
}

/// Content block types in assistant messages.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct ContentBlock {
    #[serde(rename = "type")]
    block_type: Option<String>,
    text: Option<String>,
    name: Option<String>,
    input: Option<serde_json::Value>,
}

/// Wrapper for sessions-index.json.
#[derive(Debug, Deserialize)]
struct SessionsIndex {
    entries: Vec<SessionsIndexEntry>,
}

/// Entry from sessions-index.json (Claude Code 2026+).
#[derive(Debug, Deserialize)]
struct SessionsIndexEntry {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "firstPrompt")]
    first_prompt: Option<String>,
    summary: Option<String>,
    #[serde(rename = "projectPath")]
    project_path: Option<String>,
}

/// Outcome of matching a session id against a list of transcript paths.
///
/// Ambiguity is a distinct variant rather than a `None`: an id one character short of
/// unique is something the caller can tell the user to fix, and collapsing it into
/// "not found" sends them looking for a session that is right there on disk.
pub(crate) enum TranscriptLookup {
    Found(PathBuf),
    NotFound,
    Ambiguous(usize),
}

/// Pick the transcript belonging to `session_id` out of an already-scanned path list.
///
/// Takes the paths rather than discovering them so it stays a pure function: the real
/// discovery reads `$HOME`, which a test cannot supply without mutating process-wide state
/// (the same reason `scan_project_dirs` was split out of `scan_conversations`).
///
/// A prefix is honoured only when exactly one file matches. Resolving an ambiguous prefix
/// to one of its candidates would hand the caller a session the user never asked for.
pub(crate) fn find_session_transcript(paths: &[PathBuf], session_id: &str) -> TranscriptLookup {
    let mut prefix_match: Option<&PathBuf> = None;
    let mut prefix_count = 0usize;

    for path in paths {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem == session_id {
            return TranscriptLookup::Found(path.clone());
        }
        if stem.starts_with(session_id) {
            prefix_count += 1;
            prefix_match = Some(path);
        }
    }

    match (prefix_count, prefix_match) {
        (1, Some(path)) => TranscriptLookup::Found(path.clone()),
        (0, _) => TranscriptLookup::NotFound,
        (n, _) => TranscriptLookup::Ambiguous(n),
    }
}

/// Discover all Claude project directories to scan.
/// Auto-discovers ~/.claude/projects and ~/.claude-*/projects,
/// plus any directories specified in CONVERSATION_SEARCH_EXTRA_DIRS (colon-separated).
fn discover_project_dirs(log: &dyn Fn(&str)) -> Vec<PathBuf> {
    let home = match dirs::home_dir() {
        Some(h) => h,
        None => {
            log("Warning: could not determine home directory");
            return vec![];
        }
    };

    let mut dirs = Vec::new();

    // Auto-discover: ~/.claude/projects, ~/.claude-*/projects
    match std::fs::read_dir(&home) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(e) => {
                        log(&format!(
                            "Warning: failed to read entry in {}: {}",
                            home.display(),
                            e
                        ));
                        continue;
                    }
                };
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if (name_str == ".claude" || name_str.starts_with(".claude-"))
                    && entry.path().is_dir()
                {
                    let projects = entry.path().join("projects");
                    if projects.is_dir() {
                        dirs.push(projects);
                    }
                }
            }
        }
        Err(e) => {
            log(&format!(
                "Warning: failed to read home directory {}: {}",
                home.display(),
                e
            ));
        }
    }

    // Extra dirs from env var (colon-separated, supports ~ expansion)
    if let Ok(extra) = std::env::var("CONVERSATION_SEARCH_EXTRA_DIRS") {
        for dir in extra.split(':').filter(|s| !s.is_empty()) {
            let expanded = if dir == "~" {
                home.clone()
            } else if let Some(rest) = dir.strip_prefix("~/") {
                home.join(rest)
            } else {
                PathBuf::from(dir)
            };
            if expanded.is_dir() {
                dirs.push(expanded);
            } else {
                log(&format!(
                    "Warning: CONVERSATION_SEARCH_EXTRA_DIRS entry '{}' (resolved to '{}') is not a directory, skipping",
                    dir, expanded.display()
                ));
            }
        }
    }

    dirs.sort();
    dirs.dedup();
    dirs
}

/// Count conversation files on disk without needing a DB connection.
/// Used by `status` command and unindexed file warnings.
///
/// Walks the same roots and skips the observer directory the same way `scan_project_dirs`
/// does, because the count is compared with `claude_code_sync_state`: a directory the
/// indexer never stamps would show up as permanently "not indexed". The summarizer
/// project is not skipped -- finding it means parsing transcripts, too slow for `status`.
pub fn count_conversation_files_on_disk() -> usize {
    count_conversation_files(&discover_project_dirs(&|_| {}), observer_indexing_enabled())
}

fn count_conversation_files(project_dirs: &[PathBuf], index_observer: bool) -> usize {
    let mut count = 0;
    for projects_dir in project_dirs {
        let Ok(entries) = std::fs::read_dir(projects_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let project_dir = entry.path();
            if !project_dir.is_dir()
                || (!index_observer
                    && is_observer_project_dir_name(&entry.file_name().to_string_lossy()))
            {
                continue;
            }
            let Ok(dir_entries) = std::fs::read_dir(&project_dir) else {
                continue;
            };
            count += dir_entries
                .flatten()
                .filter(|f| {
                    let path = f.path();
                    path.extension().is_some_and(|e| e == "jsonl")
                        && !path
                            .file_stem()
                            .is_some_and(|s| s.to_string_lossy().starts_with("agent-"))
                })
                .count();
        }
    }
    count
}

pub struct ConversationIndexer {
    conn: Connection,
    quiet: bool,
    force: bool,
    index_observer: bool,
    summarizer_project_hash: Option<String>,
    sessions_index_cache: HashMap<PathBuf, Option<Vec<SessionsIndexEntry>>>,
}

impl ConversationIndexer {
    pub fn new(db_path: &str, quiet: bool) -> Result<Self> {
        let conn = crate::db::connect(db_path, false)?;
        init_schema(&conn)?;

        Ok(Self {
            conn,
            quiet,
            force: false,
            index_observer: observer_indexing_enabled(),
            summarizer_project_hash: None,
            sessions_index_cache: HashMap::new(),
        })
    }

    /// Override the env-derived observer setting. Exists so tests can exercise both
    /// modes without mutating process environment.
    #[cfg(test)]
    fn set_index_observer(&mut self, enabled: bool) {
        self.index_observer = enabled;
    }

    /// Re-read transcripts even when `claude_code_sync_state` says they are unchanged.
    ///
    /// `--all` only widens the date window, so it cannot bring back files that were
    /// skipped and stamped -- notably observer transcripts, whose recovery needs this.
    pub fn set_force(&mut self, force: bool) {
        self.force = force;
    }

    fn log(&self, msg: &str) {
        if !self.quiet {
            eprintln!("{}", msg);
        }
    }

    /// Decode a Claude project directory hash name to a real filesystem path.
    fn decode_project_dir_name(dir_name: &str) -> Option<String> {
        if dir_name.is_empty() || dir_name == "-" {
            return None;
        }

        let raw_parts: Vec<&str> = dir_name.trim_start_matches('-').split('-').collect();
        if raw_parts.is_empty() {
            return None;
        }

        // Handle empty parts from double-dashes
        let mut parts = Vec::new();
        let mut i = 0;
        while i < raw_parts.len() {
            if raw_parts[i].is_empty() && i + 1 < raw_parts.len() {
                parts.push(format!(".{}", raw_parts[i + 1]));
                i += 2;
            } else if !raw_parts[i].is_empty() {
                parts.push(raw_parts[i].to_string());
                i += 1;
            } else {
                i += 1;
            }
        }

        if parts.is_empty() {
            return None;
        }

        Self::try_reconstruct_path(&parts, 0, "")
    }

    fn try_reconstruct_path(parts: &[String], idx: usize, current: &str) -> Option<String> {
        if idx >= parts.len() {
            let path = if current.is_empty() {
                "/".to_string()
            } else {
                format!("/{}", current)
            };
            return if Path::new(&path).exists() {
                Some(path)
            } else {
                None
            };
        }

        let max_consume = std::cmp::min(parts.len() - idx, 5);

        for consume in 1..=max_consume {
            let component_parts = &parts[idx..idx + consume];

            let components_to_try: Vec<String> = if consume == 1 {
                vec![component_parts[0].clone()]
            } else {
                vec![component_parts.join("."), component_parts.join("-")]
            };

            for component in &components_to_try {
                let candidate = if current.is_empty() {
                    component.clone()
                } else {
                    format!("{}/{}", current, component)
                };

                let candidate_path = format!("/{}", candidate);
                let next_idx = idx + consume;

                if next_idx == parts.len() {
                    if Path::new(&candidate_path).exists() {
                        return Some(candidate_path);
                    }
                } else if Path::new(&candidate_path).is_dir() {
                    if let Some(result) = Self::try_reconstruct_path(parts, next_idx, &candidate) {
                        return Some(result);
                    }
                }
            }
        }

        None
    }

    /// Look up session info from sessions-index.json in the project directory.
    fn lookup_session_info<'a>(
        &'a mut self,
        project_dir: &Path,
        session_id: &str,
    ) -> Option<&'a SessionsIndexEntry> {
        let index_path = project_dir.join("sessions-index.json");
        if !self.sessions_index_cache.contains_key(project_dir) {
            let entries = if index_path.exists() {
                match std::fs::read_to_string(&index_path) {
                    Ok(content) => match serde_json::from_str::<SessionsIndex>(&content) {
                        Ok(idx) => Some(idx.entries),
                        Err(e) => {
                            self.log(&format!(
                                "  Warning: failed to parse {}: {}",
                                index_path.display(),
                                e
                            ));
                            None
                        }
                    },
                    Err(e) => {
                        self.log(&format!(
                            "  Warning: failed to read {}: {}",
                            index_path.display(),
                            e
                        ));
                        None
                    }
                }
            } else {
                None
            };
            self.sessions_index_cache
                .insert(project_dir.to_path_buf(), entries);
        }

        self.sessions_index_cache
            .get(project_dir)
            .and_then(|opt| opt.as_ref())
            .and_then(|entries| entries.iter().find(|e| e.session_id == session_id))
    }

    /// Resolve repo root for a project path, using cache.
    fn resolve_repo_root(
        &self,
        project_path: &str,
        conversation_file: Option<&str>,
    ) -> Option<String> {
        // Claude Code stores project dirs as hashed names; decode from conversation file path
        let real_path = conversation_file.and_then(|conv_file| {
            let dir_name = Path::new(conv_file).parent()?.file_name()?;
            Self::decode_project_dir_name(&dir_name.to_string_lossy())
        });
        super::resolve_repo_root_cached_at(&self.conn, project_path, real_path.as_deref())
    }

    /// Fill in repo_root for conversations of every source that were indexed while
    /// their project was not (yet) a git repository.
    ///
    /// Indexing never rewrites repo_root on rows it does not re-insert, so without this
    /// a NULL written before `git init` stays NULL. Returns the number of rows updated.
    pub fn backfill_repo_roots(&self) -> Result<usize> {
        let rows: Vec<(String, String, Option<String>, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT session_id, project_path, conversation_file, COALESCE(source, 'claude_code') FROM conversations WHERE repo_root IS NULL AND project_path IS NOT NULL",
            )?;
            let rows: rusqlite::Result<Vec<_>> = stmt
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect();
            rows?
        };

        if rows.is_empty() {
            return Ok(0);
        }

        // Memoized per run, misses included: resolve_repo_root_cached_at deliberately
        // does not cache "not a repo", so without this a non-git path would spawn git
        // once per row instead of once per path.
        let mut memo: HashMap<(&str, &str, Option<&Path>), Option<String>> = HashMap::new();
        let mut updates: Vec<(&str, String)> = Vec::new();
        for (session_id, project_path, conv_file, source) in &rows {
            // Claude Code's lookup path is decoded from the transcript's project dir, so
            // that dir is part of the key: keyed on project_path alone, a miss from an
            // undecodable dir would hide a decodable one with the same cwd. Codex/OpenCode
            // store the real cwd in project_path, and their conversation_file dir says
            // nothing about the project.
            let is_claude = source == "claude_code";
            let transcript_dir = conv_file
                .as_deref()
                .filter(|_| is_claude)
                .and_then(|f| Path::new(f).parent());
            let root = memo
                .entry((source.as_str(), project_path.as_str(), transcript_dir))
                .or_insert_with(|| {
                    if is_claude {
                        self.resolve_repo_root(project_path, conv_file.as_deref())
                    } else {
                        super::resolve_repo_root_cached(&self.conn, project_path)
                    }
                });
            if let Some(root) = root {
                updates.push((session_id.as_str(), root.clone()));
            }
        }

        // Resolution writes repo_root_cache through self.conn, so it runs before the
        // transaction (same reason as in do_index_conversation).
        let tx = self.conn.unchecked_transaction()?;
        let mut updated = 0;
        for (session_id, root) in &updates {
            updated += tx.execute(
                "UPDATE conversations SET repo_root = ? WHERE session_id = ? AND repo_root IS NULL",
                rusqlite::params![root, session_id],
            )?;
        }
        tx.commit()?;

        if updated > 0 {
            self.log(&format!(
                "  Backfilled repo_root for {}/{} conversations",
                updated,
                rows.len()
            ));
        }
        Ok(updated)
    }

    pub(crate) fn discover_project_dirs(&self) -> Vec<PathBuf> {
        discover_project_dirs(&|msg| self.log(msg))
    }

    /// Scan Claude project directories for conversation files.
    /// Auto-discovers multiple profiles (e.g. ~/.claude, ~/.claude-personal).
    pub fn scan_conversations(&mut self, days_back: Option<i64>) -> Vec<PathBuf> {
        let project_dirs = self.discover_project_dirs();
        self.scan_project_dirs(&project_dirs, days_back)
    }

    /// Split out from `scan_conversations` so the skip rules can be tested against a temp
    /// directory. `discover_project_dirs` reads `$HOME`, which a test cannot supply without
    /// mutating process-wide state.
    pub(crate) fn scan_project_dirs(
        &mut self,
        project_dirs: &[PathBuf],
        days_back: Option<i64>,
    ) -> Vec<PathBuf> {
        if project_dirs.is_empty() {
            self.log("No Claude project directories found");
            return vec![];
        }

        self.log(&format!(
            "Scanning {} project directories: {}",
            project_dirs.len(),
            project_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));

        let cutoff_time = days_back.map(|d| chrono::Local::now() - chrono::TimeDelta::days(d));

        let mut conversation_files: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();

        for projects_dir in project_dirs {
            // Reset cached summarizer hash for each profile directory
            self.summarizer_project_hash = None;
            let summarizer_hash = self.get_summarizer_project_hash(projects_dir);

            let entries = match std::fs::read_dir(projects_dir) {
                Ok(e) => e,
                Err(e) => {
                    self.log(&format!(
                        "Warning: failed to read project directory {}: {}",
                        projects_dir.display(),
                        e
                    ));
                    continue;
                }
            };

            for entry in entries.flatten() {
                let project_dir = entry.path();
                if !project_dir.is_dir() {
                    continue;
                }

                // Skip summarizer project
                if summarizer_hash.as_ref().is_some_and(|hash| {
                    project_dir
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy() == *hash)
                }) {
                    continue;
                }

                // Skip claude-mem's observer project wholesale. The per-conversation
                // check in do_index_conversation catches these too, but only after
                // parsing the file -- and this directory holds tens of thousands of
                // multi-KB transcripts, so recognising it by name avoids that cost.
                if !self.index_observer
                    && project_dir
                        .file_name()
                        .is_some_and(|name| is_observer_project_dir_name(&name.to_string_lossy()))
                {
                    self.log(&format!(
                        "Skipping claude-mem observer project directory: {}",
                        project_dir.display()
                    ));
                    continue;
                }

                let dir_entries = match std::fs::read_dir(&project_dir) {
                    Ok(e) => e,
                    Err(e) => {
                        self.log(&format!(
                            "Warning: failed to read project subdirectory {}: {}",
                            project_dir.display(),
                            e
                        ));
                        continue;
                    }
                };

                for file_entry in dir_entries.flatten() {
                    let conv_file = file_entry.path();
                    if conv_file.extension().is_none_or(|e| e != "jsonl") {
                        continue;
                    }

                    // Skip agent files
                    if let Some(stem) = conv_file.file_stem() {
                        if stem.to_string_lossy().starts_with("agent-") {
                            continue;
                        }
                    }

                    // Always get mtime (used for both cutoff filter and sorting)
                    let mtime = match conv_file.metadata().and_then(|m| m.modified()) {
                        Ok(t) => t,
                        Err(_) => continue,
                    };

                    // Check modification time against cutoff
                    if let Some(ref cutoff) = cutoff_time {
                        let mtime_dt: chrono::DateTime<chrono::Local> = mtime.into();
                        if mtime_dt < *cutoff {
                            continue;
                        }
                    }

                    conversation_files.push((conv_file, mtime));
                }
            }
        }

        // Sort by cached mtime descending (no additional stat calls)
        conversation_files.sort_unstable_by_key(|b| std::cmp::Reverse(b.1));

        conversation_files.into_iter().map(|(p, _)| p).collect()
    }

    fn get_summarizer_project_hash(&mut self, projects_dir: &Path) -> Option<String> {
        if let Some(ref hash) = self.summarizer_project_hash {
            return Some(hash.clone());
        }

        let entries = std::fs::read_dir(projects_dir).ok()?;
        for entry in entries.flatten() {
            let project_dir = entry.path();
            if !project_dir.is_dir() {
                continue;
            }

            let dir_entries = match std::fs::read_dir(&project_dir) {
                Ok(e) => e,
                Err(_) => continue,
            };

            let mut checked = 0;
            for file_entry in dir_entries.flatten() {
                if checked >= 5 {
                    break;
                }
                let path = file_entry.path();
                if path.extension().is_none_or(|e| e != "jsonl") {
                    continue;
                }
                checked += 1;

                if let Ok((_, messages)) = self.parse_conversation_file(&path) {
                    if summarization::is_summarizer_conversation(&messages) {
                        let hash = project_dir.file_name()?.to_string_lossy().to_string();
                        self.summarizer_project_hash = Some(hash.clone());
                        self.log(&format!("  Detected summarizer project hash: {}", hash));
                        return Some(hash);
                    }
                }
            }
        }

        None
    }

    /// Parse a conversation JSONL file without requiring a DB/indexer.
    ///
    /// Malformed lines are skipped without logging; the number of skipped
    /// lines is returned so callers can surface partial reads. Use
    /// `parse_conversation_file` when per-line diagnostics are needed.
    pub(crate) fn parse_conversation_file_raw(
        file_path: &Path,
    ) -> Result<(Option<ConversationMeta>, Vec<Message>, usize)> {
        Self::parse_conversation_file_with_logger(file_path, None)
    }

    fn parse_conversation_file_with_logger(
        file_path: &Path,
        log_fn: Option<&dyn Fn(&str)>,
    ) -> Result<(Option<ConversationMeta>, Vec<Message>, usize)> {
        let content = std::fs::read_to_string(file_path)?;
        let mut messages = Vec::new();
        let mut seen_uuids: HashSet<String> = HashSet::new();
        let mut skipped_lines = 0usize;
        let mut summary_from_jsonl: Option<String> = None;
        let mut leaf_uuid_from_jsonl: Option<String> = None;
        let mut custom_title_found: Option<String> = None;
        let mut first_user_message: Option<String> = None;
        let mut entrypoint: Option<String> = None;

        for (line_num, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            let entry: JsonlEntry = match serde_json::from_str(line) {
                Ok(e) => e,
                Err(e) => {
                    skipped_lines += 1;
                    if let Some(log) = log_fn {
                        log(&format!(
                            "Error parsing line {} in {}: {}",
                            line_num + 1,
                            file_path.display(),
                            e
                        ));
                    }
                    continue;
                }
            };

            if entrypoint.is_none() {
                entrypoint = entry
                    .entrypoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
            }

            // Handle custom-title entries (can appear anywhere in the file)
            if entry.entry_type.as_deref() == Some("custom-title") {
                if let Some(title) = &entry.custom_title {
                    custom_title_found = Some(title.clone());
                }
                continue;
            }

            // Current format: `last-prompt` rows carry the live leaf. There is one
            // per prompt and only the last matters, so overwrite -- it wins over
            // the legacy summary-line leaf below.
            if entry.entry_type.as_deref() == Some("last-prompt") {
                if let Some(leaf) = entry.leaf_uuid {
                    if !leaf.trim().is_empty() {
                        leaf_uuid_from_jsonl = Some(leaf);
                    }
                }
                continue;
            }

            // First line is the summary (older format)
            if line_num == 0 && entry.entry_type.as_deref() == Some("summary") {
                summary_from_jsonl = entry.summary;
                leaf_uuid_from_jsonl = entry.leaf_uuid;
                continue;
            }

            // Parse message entries
            let uuid = match &entry.uuid {
                Some(u) => u.clone(),
                None => continue,
            };
            let message = match &entry.message {
                Some(m) => m,
                None => continue,
            };

            let message_type = match entry.entry_type.as_deref() {
                Some("user") | Some("assistant") => entry.entry_type.as_ref().unwrap().clone(),
                _ => continue,
            };

            // Keep the first row, as INSERT OR IGNORE does on the indexed path. A later
            // row with another parent would otherwise make every tree walker loop.
            if !seen_uuids.insert(uuid.clone()) {
                continue;
            }

            // Extract content
            let msg_content = match message.get("content") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Array(blocks)) => {
                    let mut text_parts = Vec::new();
                    for block in blocks {
                        if let Some(obj) = block.as_object() {
                            match obj.get("type").and_then(|t| t.as_str()) {
                                Some("text") => {
                                    if let Some(text) = obj.get("text").and_then(|t| t.as_str()) {
                                        text_parts.push(text.to_string());
                                    }
                                }
                                Some("thinking") => {}
                                Some("tool_use") => {
                                    let tool_name = obj
                                        .get("name")
                                        .and_then(|n| n.as_str())
                                        .unwrap_or("unknown");
                                    text_parts.push(format!("[Tool: {}]", tool_name));
                                    if let Some(input) = obj.get("input") {
                                        if let Some(cmd) =
                                            input.get("command").and_then(|c| c.as_str())
                                        {
                                            text_parts.push(cmd.to_string());
                                        }
                                    }
                                }
                                Some("tool_result") => {
                                    text_parts.push("[Tool result]".to_string());
                                }
                                _ => {}
                            }
                        }
                    }
                    text_parts.join("\n")
                }
                _ => String::new(),
            };

            // Tag rather than suppress: the body carries the agent's actual result, often
            // the most useful thing in the session. Keyed on Claude Code's own `origin`
            // field, so this never has to sniff the body for a marker string.
            let is_task_notification =
                entry.origin.as_ref().and_then(|o| o.kind.as_deref()) == Some("task-notification");
            let msg_content = if is_task_notification && !msg_content.is_empty() {
                format!("[Task notification] {}", msg_content)
            } else {
                msg_content
            };

            // Capture first user message for summary fallback. Notifications are excluded:
            // their first 100 characters are `<task-notification>` envelope boilerplate,
            // which would make the conversation summary useless in `list` and `search`.
            if first_user_message.is_none()
                && message_type == "user"
                && !is_task_notification
                && !msg_content.is_empty()
            {
                first_user_message = Some(msg_content.chars().take(100).collect());
            }

            // Model that produced this message. Claude Code stores it as
            // `message.model` on assistant entries (e.g. "claude-opus-4-6").
            // `<synthetic>` marks non-model entries, stored as NULL so it never
            // pollutes the session model list.
            let model = message
                .get("model")
                .and_then(|m| m.as_str())
                .map(str::trim)
                .filter(|m| !m.is_empty() && !m.starts_with('<'))
                .map(str::to_string);

            messages.push(Message {
                uuid,
                parent_uuid: entry.parent_uuid,
                is_sidechain: entry.is_sidechain.unwrap_or(false),
                timestamp: entry.timestamp,
                message_type,
                content: msg_content,
                session_id: entry.session_id,
                is_meta_conversation: false,
                model,
            });
        }

        let conv_meta = if summary_from_jsonl.is_some()
            || leaf_uuid_from_jsonl.is_some()
            || custom_title_found.is_some()
            || first_user_message.is_some()
            || entrypoint.is_some()
        {
            Some(ConversationMeta {
                summary: summary_from_jsonl,
                leaf_uuid: leaf_uuid_from_jsonl,
                custom_title: custom_title_found,
                first_user_message,
                entrypoint,
            })
        } else {
            None
        };

        Ok((conv_meta, messages, skipped_lines))
    }

    /// Parse a conversation JSONL file.
    pub fn parse_conversation_file(
        &self,
        file_path: &Path,
    ) -> Result<(Option<ConversationMeta>, Vec<Message>)> {
        let log = |msg: &str| self.log(msg);
        let (conv_meta, messages, _skipped_lines) =
            Self::parse_conversation_file_with_logger(file_path, Some(&log))?;
        Ok((conv_meta, messages))
    }

    /// Calculate depth of each message from root using BFS.
    ///
    /// Messages not reachable from a true root (`parent_uuid == None`) are
    /// omitted from the result; callers must choose a fallback depth for them.
    pub(crate) fn calculate_depth(messages: &[Message]) -> HashMap<String, i32> {
        let mut depths = HashMap::new();
        let children: HashMap<&str, Vec<&str>> = {
            let mut map: HashMap<&str, Vec<&str>> = HashMap::new();
            for m in messages {
                if let Some(ref parent) = m.parent_uuid {
                    map.entry(parent.as_str()).or_default().push(&m.uuid);
                }
            }
            map
        };

        // Find roots
        let mut queue: VecDeque<(&str, i32)> = VecDeque::new();
        for m in messages {
            if m.parent_uuid.is_none() {
                queue.push_back((&m.uuid, 0));
            }
        }

        // Duplicate uuid rows can close a cycle or list the same child twice; without
        // this the walk never ends or doubles the queue at every level.
        let mut visited: HashSet<&str> = HashSet::new();
        while let Some((uuid, depth)) = queue.pop_front() {
            if !visited.insert(uuid) {
                continue;
            }
            depths.insert(uuid.to_string(), depth);
            if let Some(kids) = children.get(uuid) {
                for kid in kids {
                    queue.push_back((kid, depth + 1));
                }
            }
        }

        depths
    }

    /// Mark meta-conversation messages (conversation-search usage).
    fn mark_meta_conversations(messages: &mut [Message]) -> HashSet<String> {
        let mut meta_uuids = HashSet::new();

        // Build owned maps to avoid borrowing messages
        let msg_map: HashMap<String, usize> = messages
            .iter()
            .enumerate()
            .map(|(i, m)| (m.uuid.clone(), i))
            .collect();

        let mut children_map: HashMap<String, Vec<String>> = HashMap::new();
        for m in messages.iter() {
            if let Some(ref parent) = m.parent_uuid {
                children_map
                    .entry(parent.clone())
                    .or_default()
                    .push(m.uuid.clone());
            }
        }

        // Collect parent_uuid and content info we need for traversal
        let msg_info: Vec<(String, Option<String>, String, String)> = messages
            .iter()
            .map(|m| {
                (
                    m.uuid.clone(),
                    m.parent_uuid.clone(),
                    m.message_type.clone(),
                    m.content.clone(),
                )
            })
            .collect();

        // Find all messages that use conversation-search
        let search_indices: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                summarization::message_uses_conversation_search(&m.content, &m.message_type)
            })
            .map(|(i, _)| i)
            .collect();

        for idx in search_indices {
            let uuid = msg_info[idx].0.clone();
            meta_uuids.insert(uuid.clone());

            // Walk up ancestor chain
            {
                let mut current_uuid = Some(uuid.clone());
                let mut visited = HashSet::new();
                while let Some(ref cur) = current_uuid {
                    if visited.contains(cur) {
                        break;
                    }
                    visited.insert(cur.clone());

                    if let Some(&i) = msg_map.get(cur) {
                        meta_uuids.insert(cur.clone());

                        if msg_info[i].2 == "user" {
                            let c = msg_info[i].3.trim();
                            if !c.starts_with("[Tool")
                                && !c.starts_with("<command-message>")
                                && !c.starts_with("Base directory")
                            {
                                break;
                            }
                        }
                        current_uuid = msg_info[i].1.clone();
                    } else {
                        break;
                    }
                }
            }

            // Walk down descendant chain
            {
                let mut current_uuid = uuid;
                let mut visited = HashSet::new();
                for _ in 0..20 {
                    let children = match children_map.get(&current_uuid) {
                        Some(c) if !c.is_empty() => c.clone(),
                        _ => break,
                    };

                    let child_uuid = children[0].clone();
                    if visited.contains(&child_uuid) {
                        break;
                    }
                    visited.insert(child_uuid.clone());

                    if let Some(&i) = msg_map.get(&child_uuid) {
                        if msg_info[i].2 == "user" {
                            let c = msg_info[i].3.trim();
                            if !c.starts_with("[Tool")
                                && !c.starts_with("<command-message>")
                                && !c.starts_with("Base directory")
                            {
                                break;
                            }
                        }
                        meta_uuids.insert(child_uuid.clone());
                        current_uuid = child_uuid;
                    } else {
                        break;
                    }
                }
            }
        }

        // Apply meta marking
        for m in messages.iter_mut() {
            if meta_uuids.contains(&m.uuid) {
                m.is_meta_conversation = true;
            }
        }

        meta_uuids
    }

    /// Index a single conversation file.
    pub fn index_conversation(&mut self, file_path: &Path) -> Result<()> {
        // mtime-based skip: avoid re-parsing unchanged files. If mtime is
        // unavailable (permission denied, pre-1970 clock, deleted-mid-scan)
        // we still attempt indexing — file_mtime = None signals "do not write
        // sync_state", which forces a re-attempt on the next run. Logging the
        // reason here prevents the previous silent-skip behavior where an
        // entire project could become permanently unindexable on a transient
        // stat error.
        let file_mtime = match file_path.metadata().and_then(|m| m.modified()) {
            Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => Some(d.as_secs_f64()),
                Err(e) => {
                    // Use eprintln (not self.log) so users under --quiet still
                    // see this — a missing mtime means we lose the ability to
                    // skip on re-index and silently retry the same file every
                    // single run. That deserves to surface.
                    eprintln!(
                        "Warning: cannot read mtime for {} (clock before UNIX epoch: {}), will re-attempt next run",
                        file_path.display(),
                        e
                    );
                    None
                }
            },
            Err(e) => {
                eprintln!(
                    "Warning: cannot stat {}: {} — will re-attempt next run",
                    file_path.display(),
                    e
                );
                None
            }
        };

        if let Some(mtime) = file_mtime.filter(|_| !self.force) {
            if let Ok(existing_mtime) = self.conn.query_row(
                "SELECT mtime FROM claude_code_sync_state WHERE file_path = ?",
                [file_path.to_string_lossy().as_ref()],
                |row| row.get::<_, f64>(0),
            ) {
                if (existing_mtime - mtime).abs() < 0.001 {
                    // Gradual leaf backfill: rows indexed before `last-prompt`
                    // tracking hold NULL and would otherwise never get a leaf
                    // until the transcript changes. A tail scan is far cheaper
                    // than a full reparse and unblocks abandoned-marking.
                    // Best-effort: failures just retry next run.
                    let _ = self.backfill_leaf_for_skipped_file(file_path);
                    return Ok(());
                }
            }
        }

        // do_index_conversation writes sync_state inside its single transaction,
        // so a failure leaves no orphaned conversation row AND no sync_state row,
        // guaranteeing the file is retried on the next index run.
        self.do_index_conversation(file_path, file_mtime)
    }

    /// Fill `leaf_message_uuid` for transcripts skipped by mtime.
    ///
    /// Rows indexed before `last-prompt` tracking hold NULL and would never
    /// get a leaf until the transcript changes. This scans only for the leaf
    /// (no message parsing, no message writes) so the next index gradually
    /// heals old rows without a full `--force` reparse.
    fn backfill_leaf_for_skipped_file(&self, file_path: &Path) -> Result<()> {
        let file_str = file_path.to_string_lossy().to_string();
        let sessions: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT session_id FROM conversations WHERE conversation_file = ? AND leaf_message_uuid IS NULL",
            )?;
            let mapped = stmt.query_map([file_str.as_str()], |row| row.get(0))?;
            mapped.filter_map(|r| r.ok()).collect()
        };
        if sessions.is_empty() {
            return Ok(());
        }
        let content = std::fs::read_to_string(file_path)?;
        let mut leaf: Option<String> = None;
        for line in content.lines() {
            // Fast prefilter: most lines are user/assistant messages.
            if !line.contains("last-prompt") || !line.contains("leafUuid") {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if value.get("type").and_then(|t| t.as_str()) != Some("last-prompt") {
                continue;
            }
            if let Some(l) = value.get("leafUuid").and_then(|l| l.as_str()) {
                if !l.trim().is_empty() {
                    leaf = Some(l.to_string());
                }
            }
        }
        if let Some(leaf) = leaf {
            for session_id in &sessions {
                self.conn.execute(
                    "UPDATE conversations SET leaf_message_uuid = ? WHERE session_id = ?",
                    rusqlite::params![leaf, session_id],
                )?;
            }
            self.log(&format!(
                "  Backfilled leaf for {} session(s)",
                sessions.len()
            ));
        }
        Ok(())
    }

    /// Remove the indexed conversation(s) that came from an OpenCode claude-agent
    /// transcript.
    ///
    /// Older versions indexed the transcript as a separate Claude Code conversation.
    /// Delete that conversation and its messages. `parsed_session_ids` are the session
    /// ids present in the file, so messages from a resume/shared-history file are
    /// cleaned up too. A non-owner session that already has a conversation row is left
    /// alone: it belongs to a real Claude Code session. The owner is deleted by id when
    /// its row points at this file or at a path that no longer exists (the transcript
    /// moved); if it points at another existing file, that row is a real session too.
    fn remove_indexed_transcript(
        &self,
        file_path: &Path,
        owner_session_id: Option<&str>,
        parsed_session_ids: &[String],
        file_mtime: Option<f64>,
    ) -> Result<(usize, usize)> {
        let file = file_path.to_string_lossy();
        let tx = self.conn.unchecked_transaction()?;

        // The session that owns this transcript is the duplicate, even when the
        // conversation row still names an older path (a moved transcript). Do not
        // delete it by id when that row points at a different file that still
        // exists: then the owner is a real Claude Code session, not this skip.
        let mut sessions: Vec<String> = Vec::new();
        let mut delete_owner = false;
        if let Some(owner) = owner_session_id {
            let owner_path: Option<String> = tx
                .query_row(
                    "SELECT conversation_file FROM conversations WHERE session_id = ? AND COALESCE(source, 'claude_code') = 'claude_code'",
                    [owner],
                    |row| row.get(0),
                )
                .optional()?;
            delete_owner = match owner_path.as_deref() {
                None => true, // messages without a conversation row are orphans
                Some(path) => path == file.as_ref() || !Path::new(path).exists(),
            };
            if delete_owner {
                sessions.push(owner.to_string());
            }
        }

        // Also catch rows written for this path. Scope by source: OpenCode stores
        // its own conversations against `~/.local/share/opencode/opencode.db`, and
        // a path-only delete must never touch them.
        let mut stmt = tx.prepare(
            "SELECT session_id FROM conversations WHERE conversation_file = ? AND COALESCE(source, 'claude_code') = 'claude_code'",
        )?;
        for session in stmt.query_map([file.as_ref()], |row| row.get::<_, String>(0))? {
            let session = session?;
            if !sessions.contains(&session) {
                sessions.push(session);
            }
        }
        drop(stmt);

        for session in parsed_session_ids {
            if sessions.iter().any(|existing| existing == session) {
                continue;
            }
            let has_conversation: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM conversations WHERE session_id = ?)",
                [session],
                |row| row.get(0),
            )?;
            // A session with its own conversation row elsewhere is shared history
            // (Claude Code resume re-emits parent messages); keep it.
            if !has_conversation {
                sessions.push(session.clone());
            }
        }

        let mut messages = 0usize;
        for session in &sessions {
            messages += tx.execute("DELETE FROM messages WHERE session_id = ?", [session])?;
        }

        let mut conversations = 0usize;
        if let Some(owner) = owner_session_id.filter(|_| delete_owner) {
            conversations += tx.execute(
                "DELETE FROM conversations WHERE session_id = ? AND COALESCE(source, 'claude_code') = 'claude_code'",
                [owner],
            )?;
        }
        conversations += tx.execute(
            "DELETE FROM conversations WHERE conversation_file = ? AND COALESCE(source, 'claude_code') = 'claude_code'",
            [file.as_ref()],
        )?;

        // Stamp inside the same transaction: a crash must not leave the delete
        // committed while the file looks unprocessed.
        record_sync_state(&tx, file_path, file_mtime)?;
        tx.commit()?;
        Ok((messages, conversations))
    }

    /// Internal indexing logic for a single conversation file.
    ///
    /// `file_mtime` is recorded in `claude_code_sync_state` on success (inside
    /// the same transaction as the conversation/messages writes). Pass `None`
    /// when the mtime is unavailable; the index will still proceed but won't
    /// be skipped on the next run.
    fn do_index_conversation(&mut self, file_path: &Path, file_mtime: Option<f64>) -> Result<()> {
        self.log(&format!("Indexing: {}", file_path.display()));

        let (conv_meta, mut messages) = self.parse_conversation_file(file_path)?;

        // OpenCode's claude-agent provider runs the real Claude Code binary and
        // persists its transcript. Indexing that file would duplicate the OpenCode
        // session under a second id, so skip it. Delete rows an older version wrote
        // for this file while we are here; they are the duplicate being removed.
        if conv_meta
            .as_ref()
            .and_then(|meta| meta.entrypoint.as_deref())
            == Some("opencode")
        {
            let owner_session_id = messages
                .first()
                .and_then(|message| message.session_id.clone());
            let parsed_session_ids: Vec<String> = messages
                .iter()
                .filter_map(|message| message.session_id.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let (messages_removed, conversations_removed) = self.remove_indexed_transcript(
                file_path,
                owner_session_id.as_deref(),
                &parsed_session_ids,
                file_mtime,
            )?;
            if messages_removed > 0 || conversations_removed > 0 {
                self.log(&format!(
                    "  Removed OpenCode claude-agent duplicate: {} conversation(s), {} message(s)",
                    conversations_removed, messages_removed
                ));
            } else {
                self.log("  Skipping OpenCode claude-agent transcript");
            }
            return Ok(());
        }

        // Every skip below stamps sync_state, as the observer skip does: re-running
        // cannot change the outcome until the file changes, and an unstamped file is
        // re-parsed on every run and counted as "not indexed" by `status`.
        if messages.is_empty() {
            self.log(&format!("  No messages found in {}", file_path.display()));
            record_sync_state(&self.conn, file_path, file_mtime)?;
            return Ok(());
        }

        // Skip summarizer conversations
        if summarization::is_summarizer_conversation(&messages) {
            self.log("  Skipping automated summarizer conversation");
            record_sync_state(&self.conn, file_path, file_mtime)?;
            return Ok(());
        }

        // Backstop for observer transcripts that the directory-name check in
        // scan_conversations missed -- claude-mem changing its layout, or a path reaching
        // us through CONVERSATION_SEARCH_EXTRA_DIRS.
        if !self.index_observer && summarization::is_observer_conversation(&messages) {
            self.log("  Skipping claude-mem observer conversation");
            record_sync_state(&self.conn, file_path, file_mtime)?;
            return Ok(());
        }

        // Mark meta-conversations
        let meta_uuids = Self::mark_meta_conversations(&mut messages);
        if !meta_uuids.is_empty() {
            self.log(&format!(
                "  Marking {} meta-search messages (~{} pairs)",
                meta_uuids.len(),
                meta_uuids.len() / 2
            ));
        }

        // Extract project path from file location
        let dir_name = file_path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        let decoded_path = Self::decode_project_dir_name(&dir_name);
        let decode_succeeded = decoded_path.is_some();
        let mut project_path = decoded_path.unwrap_or_else(|| {
            let naive = dir_name.replace('-', "/");
            if naive.starts_with('/') {
                naive
            } else {
                format!("/{}", naive)
            }
        });

        // Get session ID
        let session_id = match messages[0].session_id.as_ref() {
            Some(s) => s.clone(),
            None => {
                self.log(&format!("  No session_id found in {}", file_path.display()));
                record_sync_state(&self.conn, file_path, file_mtime)?;
                return Ok(());
            }
        };

        // Calculate depths
        let depths = Self::calculate_depth(&messages);

        // Resolve conversation summary using priority chain:
        // 1. JSONL summary line (older format)
        // 2. JSONL custom-title line
        // 3. sessions-index.json summary
        // 4. sessions-index.json firstPrompt (truncated to 100 chars)
        // 5. First user message (truncated to 100 chars)
        // 6. "Untitled conversation"
        let project_dir = file_path.parent().map(|p| p.to_path_buf());
        let session_info = project_dir.as_ref().and_then(|pd| {
            self.lookup_session_info(pd, &session_id).map(|e| {
                (
                    e.summary.clone(),
                    e.first_prompt.clone(),
                    e.project_path.clone(),
                )
            })
        });
        let (si_summary, si_first_prompt, si_project_path) = match session_info {
            Some((s, fp, pp)) => (s, fp, pp),
            None => (None, None, None),
        };

        // Use sessions-index.json projectPath as fallback when decode failed
        if !decode_succeeded {
            if let Some(ref pp) = si_project_path {
                if !pp.is_empty() {
                    project_path = pp.clone();
                }
            }
        }

        // Each step rejects blanks rather than only None: an empty or whitespace-only
        // title upstream would otherwise win the chain and be stored, and `list` has no
        // way to tell that apart from a real summary. Falling through to the next source
        // is what the chain is for.
        let non_blank = |s: String| Some(s).filter(|v| !v.trim().is_empty());
        let conversation_summary = conv_meta
            .as_ref()
            .and_then(|m| m.summary.clone())
            .and_then(non_blank)
            .or_else(|| {
                conv_meta
                    .as_ref()
                    .and_then(|m| m.custom_title.clone())
                    .and_then(non_blank)
            })
            .or_else(|| si_summary.and_then(non_blank))
            .or_else(|| {
                si_first_prompt
                    .map(|fp| fp.chars().take(100).collect())
                    .and_then(non_blank)
            })
            .or_else(|| {
                conv_meta
                    .as_ref()
                    .and_then(|m| m.first_user_message.clone())
                    .and_then(non_blank)
            })
            .unwrap_or_else(|| "Untitled conversation".to_string());

        // Resolve repo_root before opening the write transaction — it shells
        // out to `git` and writes to `repo_root_cache` via self.conn, which
        // would conflict with the outer transaction we're about to open.
        let repo_root = self.resolve_repo_root(&project_path, Some(&file_path.to_string_lossy()));

        // Pick root message (used only on the INSERT path).
        let root_message_uuid = messages
            .iter()
            .find(|m| m.parent_uuid.is_none())
            .map(|m| m.uuid.clone())
            .unwrap_or_else(|| messages[0].uuid.clone());

        // -------- single write transaction --------
        // Conversation upsert, messages insert, and sync_state update all live
        // in this tx so failure rolls back atomically and we never end up with
        // an orphan conversations row (was the cause of the message_count > 0
        // but messages = 0 bug).
        let tx = self.conn.unchecked_transaction()?;

        // Check if already indexed
        let existing: Option<String> = tx
            .query_row(
                "SELECT indexed_at FROM conversations WHERE session_id = ?",
                [&session_id],
                |row| row.get(0),
            )
            .ok();

        let is_update;
        let messages_to_insert;

        // Distinct models in first-seen order, from the full transcript so the
        // value stays correct on both insert and incremental update paths.
        let session_model = super::distinct_model_list(
            &messages.iter().map(|m| m.model.clone()).collect::<Vec<_>>(),
        );

        if let Some(ref indexed_at) = existing {
            self.log(&format!(
                "  Already indexed at {}, checking for new messages...",
                indexed_at
            ));

            // Read the existing UUIDs with full error propagation. Silently
            // dropping a row here would make that message look "new" on the
            // next pass and re-insert it, inflating duplicate counts. Worse,
            // the message could end up attributed to a different session.
            let existing_uuids: HashSet<String> = {
                let mut stmt =
                    tx.prepare("SELECT message_uuid FROM messages WHERE session_id = ?")?;
                let rows: rusqlite::Result<HashSet<String>> =
                    stmt.query_map([&session_id], |row| row.get(0))?.collect();
                rows?
            };

            let new_messages: Vec<&Message> = messages
                .iter()
                .filter(|m| !existing_uuids.contains(&m.uuid))
                .collect();

            if new_messages.is_empty() {
                // No new messages, but the model columns may still be empty for
                // rows indexed before model tracking existed. Backfill those in
                // place so a forced re-index repairs old sessions without
                // deleting and re-inserting every message.
                let backfilled = Self::backfill_models(&tx, &session_id, &messages)?;
                if backfilled > 0 {
                    self.log(&format!("  Backfilled model for {} messages", backfilled));
                }
                // Keep conversations.model in sync even when no message changed.
                tx.execute(
                    "UPDATE conversations SET model = ? WHERE session_id = ? AND (model IS NULL OR model != ?)",
                    rusqlite::params![session_model, session_id, session_model],
                )?;
                // Still record sync_state so we don't re-parse unchanged file.
                record_sync_state(&tx, file_path, file_mtime)?;
                tx.commit()?;
                return Ok(());
            }

            self.log(&format!(
                "  Found {} new messages (total: {})",
                new_messages.len(),
                messages.len()
            ));

            // Update conversation metadata. message_count is set to 0 here as a
            // placeholder; the real value is computed via COUNT(*) after the
            // message INSERTs below (since INSERT OR IGNORE may skip rows whose
            // UUIDs already exist under a different session_id — Claude Code
            // resume sessions re-emit parent messages).
            tx.execute(
                "UPDATE conversations SET last_message_at = ?, message_count = 0, leaf_message_uuid = ?, conversation_summary = ?, project_path = ?, model = ?, indexed_at = CURRENT_TIMESTAMP WHERE session_id = ?",
                rusqlite::params![
                    messages.last().and_then(|m| m.timestamp.as_ref()),
                    conv_meta.as_ref().and_then(|m| m.leaf_uuid.as_ref()),
                    conversation_summary,
                    project_path,
                    session_model,
                    session_id,
                ],
            )?;

            is_update = true;
            messages_to_insert = new_messages.into_iter().cloned().collect::<Vec<_>>();
        } else {
            // New conversation. message_count placeholder is 0; corrected after
            // message INSERTs via COUNT(*) (see comment in the UPDATE branch).
            tx.execute(
                "INSERT INTO conversations (session_id, project_path, repo_root, conversation_file, root_message_uuid, leaf_message_uuid, conversation_summary, first_message_at, last_message_at, message_count, model) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?)",
                rusqlite::params![
                    session_id,
                    project_path,
                    repo_root,
                    file_path.to_string_lossy(),
                    root_message_uuid,
                    conv_meta.as_ref().and_then(|m| m.leaf_uuid.as_ref()),
                    conversation_summary,
                    messages[0].timestamp,
                    messages.last().and_then(|m| m.timestamp.as_ref()),
                    session_model,
                ],
            )?;

            is_update = false;
            messages_to_insert = messages.clone();
        }

        // Classify tool noise
        let tool_noise_uuids: HashSet<String> = messages_to_insert
            .iter()
            .filter(|m| summarization::is_tool_noise(&m.content, &m.message_type))
            .map(|m| m.uuid.clone())
            .collect();

        // Insert messages. INSERT OR IGNORE handles the legitimate case of
        // Claude Code resume sessions re-emitting parent messages with the
        // same global message_uuid under a new session_id. Message content is
        // immutable, so keeping the original row and skipping the duplicate is
        // correct. Do NOT replace this with plain INSERT — it will fail on
        // PRIMARY KEY violation and roll the whole transaction back, which is
        // exactly the bug we're fixing here.
        for message in &messages_to_insert {
            tx.execute(
                "INSERT OR IGNORE INTO messages (message_uuid, session_id, parent_uuid, is_sidechain, depth, timestamp, message_type, project_path, conversation_file, full_content, is_meta_conversation, is_tool_noise, model) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![
                    message.uuid,
                    session_id,
                    message.parent_uuid,
                    message.is_sidechain,
                    depths.get(&message.uuid).unwrap_or(&0),
                    message.timestamp,
                    message.message_type,
                    project_path,
                    file_path.to_string_lossy(),
                    message.content,
                    message.is_meta_conversation,
                    tool_noise_uuids.contains(&message.uuid),
                    message.model,
                ],
            )?;
        }

        // OR IGNORE skips rows whose UUID already exists under a sister session,
        // leaving their model NULL when they predate model tracking. Backfill
        // those in place; content is immutable so only the model is updated.
        for message in &messages_to_insert {
            if let Some(model) = message.model.as_deref() {
                tx.execute(
                    "UPDATE messages SET model = ? WHERE message_uuid = ? AND model IS NULL",
                    rusqlite::params![model, message.uuid],
                )?;
            }
        }

        // Recompute message_count from the actual rows in messages. This is
        // the single source of truth and correctly accounts for OR IGNORE skips.
        let actual_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?",
            [&session_id],
            |row| row.get(0),
        )?;

        // Edge case: a fresh INSERT where every parsed message UUID collided
        // with an existing row in another session (Claude Code resume where
        // the sister session was indexed first). The content is already
        // searchable under the sister session_id; keeping a 0-message conv
        // row here would be misleading metadata that show up in `list` but
        // be invisible to content search. Drop it. We still write sync_state
        // below so we don't re-parse this file on every subsequent index run.
        let dropped_ghost = !is_update && actual_count == 0;
        if dropped_ghost {
            tx.execute(
                "DELETE FROM conversations WHERE session_id = ?",
                [&session_id],
            )?;
            self.log(&format!(
                "  All {} messages already attributed to a sister session — dropping empty conversation row",
                messages_to_insert.len()
            ));
        } else {
            tx.execute(
                "UPDATE conversations SET message_count = ? WHERE session_id = ?",
                rusqlite::params![actual_count, &session_id],
            )?;
        }

        // Record sync_state inside the same tx so it never gets ahead of the
        // actual data on disk.
        record_sync_state(&tx, file_path, file_mtime)?;

        tx.commit()?;

        if !tool_noise_uuids.is_empty() {
            self.log(&format!(
                "  Marked {} messages as tool noise",
                tool_noise_uuids.len()
            ));
        }

        if dropped_ghost {
            // Already logged the drop above; suppress the misleading
            // "Indexed N messages" footer.
        } else if is_update {
            self.log(&format!(
                "  Added {} new messages",
                messages_to_insert.len()
            ));
        } else {
            self.log(&format!("  Indexed {} messages", messages_to_insert.len()));
        }

        Ok(())
    }

    /// Count the claude-mem observer sessions currently held in the index.
    pub fn count_observer_sessions(&self) -> Result<i64> {
        let count = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM ({})", OBSERVER_SESSION_SELECT_SQL),
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// How many observer sessions there are, plus a sample of them, from one scan.
    ///
    /// Returns `(count, [(session_id, project_path, first_message_at)])`. The sample exists
    /// because detection is a substring match driving an irreversible delete: the caller has
    /// to be able to spot a session that only looks like an observer transcript.
    ///
    /// Materialised into a temp table rather than evaluated twice.
    /// `OBSERVER_SESSION_SELECT_SQL` partitions by `session_id` and orders by `timestamp`,
    /// and no index covers that pair (nor the `message_type = 'user'` predicate), so every
    /// evaluation is a full scan of `messages` plus a sort.
    pub fn survey_observer_sessions(
        &self,
        sample_limit: i64,
    ) -> Result<(i64, Vec<ObserverSessionSample>)> {
        // The temp table is connection-scoped and shares its name with the one in
        // prune_observer_sessions, so an error path that left one behind would poison the
        // next call in the same process.
        self.conn.execute_batch(&format!(
            "DROP TABLE IF EXISTS observer_sessions;
             CREATE TEMP TABLE observer_sessions AS {};",
            OBSERVER_SESSION_SELECT_SQL
        ))?;

        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM observer_sessions", [], |row| {
                    row.get(0)
                })?;

        let mut stmt = self.conn.prepare(
            "SELECT c.session_id,
                    COALESCE(c.project_path, ''),
                    COALESCE(c.first_message_at, '')
             FROM conversations c
             JOIN observer_sessions o ON o.session_id = c.session_id
             ORDER BY c.first_message_at DESC
             LIMIT ?",
        )?;
        let sample = stmt
            .query_map([sample_limit], |row| {
                Ok(ObserverSessionSample {
                    session_id: row.get(0)?,
                    project_path: row.get(1)?,
                    first_message_at: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        self.conn.execute_batch("DROP TABLE observer_sessions;")?;
        Ok((count, sample))
    }

    /// Rebuild the full-text index from `messages`.
    ///
    /// Non-destructive, and the only way to clear entries stranded by the pre-0.15.0
    /// delete trigger. Those entries are worse than dead weight: `messages.rowid` is
    /// implicit and gets reused, so a stranded posting eventually points at an unrelated
    /// message and search returns it as a match with no error anywhere.
    pub fn rebuild_fts(&mut self) -> Result<()> {
        self.conn.execute(
            "INSERT INTO message_content_fts(message_content_fts) VALUES('rebuild')",
            [],
        )?;
        Ok(())
    }

    /// Delete every indexed claude-mem observer session and rebuild the full-text index.
    ///
    /// Sessions are identified once, up front, and both tables are then deleted by that
    /// id set. Deriving the conversations half from "rows with no messages" instead would
    /// also destroy legitimately message-less conversations, which the raw-transcript
    /// fallback in search depends on. Leaving conversations rows behind is equally wrong:
    /// `repair_orphan_conversations` would keep trying to resurrect them on every index.
    ///
    /// Returns the number of sessions removed.
    pub fn prune_observer_sessions(&mut self) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;

        tx.execute_batch(&format!(
            "DROP TABLE IF EXISTS observer_sessions;
             CREATE TEMP TABLE observer_sessions AS {};",
            OBSERVER_SESSION_SELECT_SQL
        ))?;

        let removed: i64 = tx.query_row("SELECT COUNT(*) FROM observer_sessions", [], |row| {
            row.get(0)
        })?;

        // Dropped for the duration of the delete: the trigger would fire once per row to
        // unindex content that the rebuild below regenerates wholesale. On a database
        // still carrying duplicated postings from the old trigger, feeding those rows
        // back through 'delete' is also not well-defined.
        tx.execute_batch("DROP TRIGGER IF EXISTS messages_ad;")?;

        tx.execute(
            "DELETE FROM conversations WHERE session_id IN (SELECT session_id FROM observer_sessions)",
            [],
        )?;
        tx.execute(
            "DELETE FROM messages WHERE session_id IN (SELECT session_id FROM observer_sessions)",
            [],
        )?;
        tx.execute_batch("DROP TABLE observer_sessions;")?;
        tx.execute_batch(FTS_SYNC_TRIGGERS)?;

        tx.execute(
            "INSERT INTO message_content_fts(message_content_fts) VALUES('rebuild')",
            [],
        )?;

        tx.commit()?;
        Ok(removed)
    }

    /// Repair conversations rows whose message rows are missing.
    ///
    /// Background: a pre-0.12.1 bug could leave `conversations` rows with
    /// `message_count > 0` but no rows in `messages` (failed message INSERT
    /// rolled back while the conversations row was already committed). Such
    /// rows are invisible to content search even though `list` returns them.
    ///
    /// This deletes the orphaned conversations rows plus their sync_state
    /// entries, so the next index run re-parses the JSONL from scratch. Now
    /// that the indexer is transactional, freshly-indexed conversations cannot
    /// re-enter this state.
    ///
    /// Returns the number of conversations repaired.
    pub fn repair_orphan_conversations(&mut self) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;

        // Collect orphan session_ids and their conversation_file paths.
        // Full error propagation (not filter_map) so a schema drift surfaces
        // immediately instead of silently under-reporting.
        let orphans: Vec<(String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT c.session_id, c.conversation_file
                 FROM conversations c
                 LEFT JOIN messages m ON m.session_id = c.session_id
                 WHERE c.message_count > 0
                   AND COALESCE(c.source, 'claude_code') = 'claude_code'
                 GROUP BY c.session_id
                 HAVING COUNT(m.message_uuid) = 0",
            )?;
            let rows: rusqlite::Result<Vec<_>> = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })?
                .collect();
            rows?
        };

        if orphans.is_empty() {
            return Ok(0);
        }

        for (session_id, conv_file) in &orphans {
            self.log(&format!("  Repairing orphan session {}", session_id));
            if let Some(path) = conv_file {
                tx.execute(
                    "DELETE FROM claude_code_sync_state WHERE file_path = ?",
                    [path],
                )?;
            }
            tx.execute(
                "DELETE FROM conversations WHERE session_id = ?",
                [session_id],
            )?;
        }

        tx.commit()?;
        Ok(orphans.len())
    }

    /// Index all conversations from the last N days.
    #[allow(dead_code)]
    pub fn index_all(&mut self, days_back: Option<i64>) -> Result<()> {
        let files = self.scan_conversations(days_back);
        self.log(&format!(
            "Found {} conversation files to index",
            files.len()
        ));

        let total = files.len();
        for (i, file_path) in files.into_iter().enumerate() {
            self.log(&format!("\n[{}/{}]", i + 1, total));
            if let Err(e) = self.index_conversation(&file_path) {
                self.log(&format!("  Error indexing {}: {}", file_path.display(), e));
            }
        }

        if let Err(e) = self.backfill_repo_roots() {
            self.log(&format!("  repo_root backfill failed: {}", e));
        }
        self.log("\nIndexing complete!");
        Ok(())
    }

    /// The indexer's connection, for work that runs after indexing (bigram drain).
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_parse_env_flag_accepts_common_spellings() {
        for raw in ["1", "true", "TRUE", " on ", "yes"] {
            assert_eq!(parse_env_flag(raw), Some(true), "raw = {:?}", raw);
        }
        for raw in ["0", "false", "OFF", "no", ""] {
            assert_eq!(parse_env_flag(raw), Some(false), "raw = {:?}", raw);
        }
    }

    #[test]
    fn test_parse_env_flag_rejects_unknown_values() {
        // Unknown must be distinguishable from "off" so the caller can say something.
        // Silently reading `maybe` as off is the bug this replaced.
        assert_eq!(parse_env_flag("maybe"), None);
        assert_eq!(parse_env_flag("2"), None);
    }

    fn create_test_indexer() -> (tempfile::TempDir, ConversationIndexer) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db").to_string_lossy().to_string();
        let indexer = ConversationIndexer::new(&db_path, true).unwrap();
        (dir, indexer)
    }

    fn write_temp_jsonl(lines: &[&str]) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        for line in lines {
            writeln!(file, "{}", line).unwrap();
        }
        file.flush().unwrap();
        file
    }

    fn stored_summary(indexer: &ConversationIndexer, session: &str) -> String {
        indexer
            .connection()
            .query_row(
                "SELECT conversation_summary FROM conversations WHERE session_id = ?",
                [session],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// A blank summary must fall through the chain, not win it.
    ///
    /// The point of the priority chain is that a source with nothing in it defers to the
    /// next one. Rejecting only `None` and not `"   "` stores whitespace, and `list` then
    /// renders a row with no title and no way to tell that from a rendering fault.
    #[test]
    fn test_blank_jsonl_summary_falls_through_to_custom_title() {
        let (_dir, mut indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"summary","summary":"   ","leafUuid":"u2"}"#,
            r#"{"type":"custom-title","customTitle":"Real Title"}"#,
            r#"{"uuid":"u0","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"blank1","message":{"role":"user","content":"hello"}}"#,
        ]);

        indexer.index_conversation(file.path()).unwrap();

        assert_eq!(stored_summary(&indexer, "blank1"), "Real Title");
    }

    /// With every source blank, the chain must land on the placeholder rather than on one
    /// of the blanks.
    #[test]
    fn test_blank_everything_falls_through_to_untitled() {
        let (_dir, mut indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"summary","summary":"  ","leafUuid":"u2"}"#,
            r#"{"uuid":"u0","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"blank2","message":{"role":"user","content":"   "}}"#,
        ]);

        indexer.index_conversation(file.path()).unwrap();

        assert_eq!(
            stored_summary(&indexer, "blank2"),
            "Untitled conversation",
            "a whitespace summary must not be stored"
        );
    }

    fn stored_leaf(indexer: &ConversationIndexer, session: &str) -> Option<String> {
        indexer
            .connection()
            .query_row(
                "SELECT leaf_message_uuid FROM conversations WHERE session_id = ?",
                [session],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Current format carries the live leaf on `last-prompt` rows, not on a
    /// first-line summary. The last row wins; empty values are ignored.
    #[test]
    fn test_last_prompt_leaf_wins_and_empty_ignored() {
        let (_dir, mut indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"custom-title","customTitle":"T"}"#,
            r#"{"uuid":"u0","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"leaf1","message":{"role":"user","content":"hi"}}"#,
            r#"{"type":"last-prompt","leafUuid":"u0","sessionId":"leaf1"}"#,
            r#"{"uuid":"u1","parentUuid":"u0","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"leaf1","message":{"role":"assistant","content":"yo"}}"#,
            r#"{"type":"last-prompt","leafUuid":"u1","sessionId":"leaf1"}"#,
            r#"{"type":"last-prompt","leafUuid":"   ","sessionId":"leaf1"}"#,
        ]);

        indexer.index_conversation(file.path()).unwrap();

        assert_eq!(stored_leaf(&indexer, "leaf1").as_deref(), Some("u1"));
    }

    #[test]
    fn test_parse_conversation_file_basic() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"summary","summary":"Test conversation","leafUuid":"uuid3"}"#,
            r#"{"uuid":"uuid1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sess1","message":{"role":"user","content":"Hello world"}}"#,
            r#"{"uuid":"uuid2","parentUuid":"uuid1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sess1","message":{"role":"assistant","content":[{"type":"text","text":"Hi there!"}]}}"#,
            r#"{"uuid":"uuid3","parentUuid":"uuid2","isSidechain":false,"timestamp":"2025-01-15T10:02:00Z","type":"user","sessionId":"sess1","message":{"role":"user","content":"How are you?"}}"#,
        ]);

        let (summary, messages) = indexer.parse_conversation_file(file.path()).unwrap();

        // Verify conversation meta
        let summary = summary.unwrap();
        assert_eq!(summary.summary.as_deref(), Some("Test conversation"));
        assert_eq!(summary.leaf_uuid.as_deref(), Some("uuid3"));
        assert!(summary.custom_title.is_none());
        assert_eq!(summary.first_user_message.as_deref(), Some("Hello world"));

        // Verify messages
        assert_eq!(messages.len(), 3);

        assert_eq!(messages[0].uuid, "uuid1");
        assert_eq!(messages[0].message_type, "user");
        assert_eq!(messages[0].content, "Hello world");
        assert!(messages[0].parent_uuid.is_none());

        assert_eq!(messages[1].uuid, "uuid2");
        assert_eq!(messages[1].message_type, "assistant");
        assert_eq!(messages[1].content, "Hi there!");
        assert_eq!(messages[1].parent_uuid.as_deref(), Some("uuid1"));

        assert_eq!(messages[2].uuid, "uuid3");
        assert_eq!(messages[2].message_type, "user");
        assert_eq!(messages[2].content, "How are you?");
    }

    #[test]
    fn test_parse_conversation_file_logs_malformed_json_lines() {
        let file = write_temp_jsonl(&[
            r#"{"uuid":"uuid1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sess1","message":{"role":"user","content":"Hello world"}}"#,
            r#"{"uuid":"broken""#,
            r#"{"uuid":"uuid2","parentUuid":"uuid1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sess1","message":{"role":"assistant","content":"Hi"}}"#,
        ]);
        let logs = std::cell::RefCell::new(Vec::new());
        let log = |msg: &str| logs.borrow_mut().push(msg.to_string());

        let (_, messages, skipped_lines) =
            ConversationIndexer::parse_conversation_file_with_logger(file.path(), Some(&log))
                .unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(skipped_lines, 1);
        let logs = logs.borrow();
        assert_eq!(logs.len(), 1);
        assert!(logs[0].contains("Error parsing line 2"));
        assert!(logs[0].contains(file.path().to_string_lossy().as_ref()));
    }

    #[test]
    fn test_parse_content_blocks_text() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"summary","summary":"test","leafUuid":"u1"}"#,
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"assistant","sessionId":"s1","message":{"role":"assistant","content":[{"type":"text","text":"First part"},{"type":"text","text":"Second part"}]}}"#,
        ]);

        let (_, messages) = indexer.parse_conversation_file(file.path()).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "First part\nSecond part");
    }

    #[test]
    fn test_parse_model_from_assistant_message() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"s1","message":{"role":"user","content":"hi"}}"#,
            r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"s1","message":{"role":"assistant","model":"claude-opus-4-6","content":"hello"}}"#,
            r#"{"uuid":"u3","parentUuid":"u2","isSidechain":false,"timestamp":"2025-01-15T10:02:00Z","type":"assistant","sessionId":"s1","message":{"role":"assistant","model":"<synthetic>","content":"sys"}}"#,
        ]);

        let (_, messages) = indexer.parse_conversation_file(file.path()).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].model, None, "user messages carry no model");
        assert_eq!(messages[1].model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(
            messages[2].model, None,
            "<synthetic> is not a model and must stay NULL"
        );
    }

    #[test]
    fn test_index_stores_message_and_session_models() {
        let (_dir, mut indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sess-model","message":{"role":"user","content":"hi"}}"#,
            r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sess-model","message":{"role":"assistant","model":"claude-opus-4-6","content":"first"}}"#,
            r#"{"uuid":"u3","parentUuid":"u2","isSidechain":false,"timestamp":"2025-01-15T10:02:00Z","type":"assistant","sessionId":"sess-model","message":{"role":"assistant","model":"claude-opus-4-5","content":"second"}}"#,
        ]);

        indexer.index_conversation(file.path()).unwrap();

        let session_model: Option<String> = indexer
            .connection()
            .query_row(
                "SELECT model FROM conversations WHERE session_id = 'sess-model'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            session_model.as_deref(),
            Some("claude-opus-4-6,claude-opus-4-5"),
            "distinct models in first-seen order"
        );
        let m2: Option<String> = indexer
            .connection()
            .query_row(
                "SELECT model FROM messages WHERE message_uuid = 'u2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(m2.as_deref(), Some("claude-opus-4-6"));
    }

    #[test]
    fn test_reindex_backfills_missing_models() {
        let (_dir, mut indexer) = create_test_indexer();
        // v1 without models (as written before model tracking existed).
        let file = write_temp_jsonl(&[
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sess-backfill","message":{"role":"user","content":"hi"}}"#,
            r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sess-backfill","message":{"role":"assistant","content":"hello"}}"#,
        ]);
        indexer.index_conversation(file.path()).unwrap();
        let before: Option<String> = indexer
            .connection()
            .query_row(
                "SELECT model FROM messages WHERE message_uuid = 'u2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(before, None);

        // v2 adds the model to the same UUIDs; force reparse like the
        // post-migration sync-state clear does.
        std::fs::write(
            file.path(),
            "{\"uuid\":\"u1\",\"parentUuid\":null,\"isSidechain\":false,\"timestamp\":\"2025-01-15T10:00:00Z\",\"type\":\"user\",\"sessionId\":\"sess-backfill\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n\
             {\"uuid\":\"u2\",\"parentUuid\":\"u1\",\"isSidechain\":false,\"timestamp\":\"2025-01-15T10:01:00Z\",\"type\":\"assistant\",\"sessionId\":\"sess-backfill\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-opus-4-6\",\"content\":\"hello\"}}\n",
        )
        .unwrap();
        indexer.set_force(true);
        indexer.index_conversation(file.path()).unwrap();

        let after: Option<String> = indexer
            .connection()
            .query_row(
                "SELECT model FROM messages WHERE message_uuid = 'u2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(after.as_deref(), Some("claude-opus-4-6"));
        let session_model: Option<String> = indexer
            .connection()
            .query_row(
                "SELECT model FROM conversations WHERE session_id = 'sess-backfill'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(session_model.as_deref(), Some("claude-opus-4-6"));
    }

    #[test]
    fn test_parse_content_blocks_tool_use() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"summary","summary":"test","leafUuid":"u1"}"#,
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"assistant","sessionId":"s1","message":{"role":"assistant","content":[{"type":"tool_use","name":"Read","input":{"file_path":"/tmp/test.txt"}}]}}"#,
        ]);

        let (_, messages) = indexer.parse_conversation_file(file.path()).unwrap();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].content.contains("[Tool: Read]"));
    }

    #[test]
    fn test_parse_content_blocks_tool_result() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"summary","summary":"test","leafUuid":"u1"}"#,
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"assistant","sessionId":"s1","message":{"role":"assistant","content":[{"type":"tool_result"},{"type":"text","text":"Done"}]}}"#,
        ]);

        let (_, messages) = indexer.parse_conversation_file(file.path()).unwrap();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].content.contains("[Tool result]"));
        assert!(messages[0].content.contains("Done"));
    }

    #[test]
    fn test_parse_content_blocks_thinking() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"summary","summary":"test","leafUuid":"u1"}"#,
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"assistant","sessionId":"s1","message":{"role":"assistant","content":[{"type":"thinking","text":"internal thoughts"},{"type":"text","text":"Visible response"}]}}"#,
        ]);

        let (_, messages) = indexer.parse_conversation_file(file.path()).unwrap();
        assert_eq!(messages.len(), 1);
        // Thinking blocks should be skipped
        assert!(!messages[0].content.contains("internal thoughts"));
        assert_eq!(messages[0].content, "Visible response");
    }

    #[test]
    fn test_calculate_depth_linear() {
        let messages = vec![
            Message {
                uuid: "a".to_string(),
                parent_uuid: None,
                is_sidechain: false,
                timestamp: Some("2025-01-01T00:00:00Z".to_string()),
                message_type: "user".to_string(),
                content: "msg a".to_string(),
                session_id: Some("s1".to_string()),
                is_meta_conversation: false,
                model: None,
            },
            Message {
                uuid: "b".to_string(),
                parent_uuid: Some("a".to_string()),
                is_sidechain: false,
                timestamp: Some("2025-01-01T00:01:00Z".to_string()),
                message_type: "assistant".to_string(),
                content: "msg b".to_string(),
                session_id: Some("s1".to_string()),
                is_meta_conversation: false,
                model: None,
            },
            Message {
                uuid: "c".to_string(),
                parent_uuid: Some("b".to_string()),
                is_sidechain: false,
                timestamp: Some("2025-01-01T00:02:00Z".to_string()),
                message_type: "user".to_string(),
                content: "msg c".to_string(),
                session_id: Some("s1".to_string()),
                is_meta_conversation: false,
                model: None,
            },
        ];

        let depths = ConversationIndexer::calculate_depth(&messages);
        assert_eq!(depths["a"], 0);
        assert_eq!(depths["b"], 1);
        assert_eq!(depths["c"], 2);
    }

    #[test]
    fn test_calculate_depth_branching() {
        // Tree:  root -> child1 -> grandchild
        //             -> child2
        let messages = vec![
            Message {
                uuid: "root".to_string(),
                parent_uuid: None,
                is_sidechain: false,
                timestamp: Some("2025-01-01T00:00:00Z".to_string()),
                message_type: "user".to_string(),
                content: "root".to_string(),
                session_id: Some("s1".to_string()),
                is_meta_conversation: false,
                model: None,
            },
            Message {
                uuid: "child1".to_string(),
                parent_uuid: Some("root".to_string()),
                is_sidechain: false,
                timestamp: Some("2025-01-01T00:01:00Z".to_string()),
                message_type: "assistant".to_string(),
                content: "child1".to_string(),
                session_id: Some("s1".to_string()),
                is_meta_conversation: false,
                model: None,
            },
            Message {
                uuid: "child2".to_string(),
                parent_uuid: Some("root".to_string()),
                is_sidechain: true,
                timestamp: Some("2025-01-01T00:02:00Z".to_string()),
                message_type: "assistant".to_string(),
                content: "child2".to_string(),
                session_id: Some("s1".to_string()),
                is_meta_conversation: false,
                model: None,
            },
            Message {
                uuid: "grandchild".to_string(),
                parent_uuid: Some("child1".to_string()),
                is_sidechain: false,
                timestamp: Some("2025-01-01T00:03:00Z".to_string()),
                message_type: "user".to_string(),
                content: "grandchild".to_string(),
                session_id: Some("s1".to_string()),
                is_meta_conversation: false,
                model: None,
            },
        ];

        let depths = ConversationIndexer::calculate_depth(&messages);
        assert_eq!(depths["root"], 0);
        assert_eq!(depths["child1"], 1);
        assert_eq!(depths["child2"], 1);
        assert_eq!(depths["grandchild"], 2);
    }

    fn tree_msg(uuid: &str, parent: Option<&str>) -> Message {
        Message {
            uuid: uuid.to_string(),
            parent_uuid: parent.map(str::to_string),
            is_sidechain: false,
            timestamp: None,
            message_type: "user".to_string(),
            content: uuid.to_string(),
            session_id: Some("s1".to_string()),
            is_meta_conversation: false,
            model: None,
        }
    }

    /// Runs `calculate_depth` on a worker thread so a regression fails the test
    /// instead of hanging the whole suite.
    fn depths_within_timeout(messages: Vec<Message>) -> HashMap<String, i32> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(ConversationIndexer::calculate_depth(&messages));
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("calculate_depth did not terminate")
    }

    #[test]
    fn test_calculate_depth_terminates_when_duplicate_uuid_forms_cycle() {
        // A second "b" row whose parent is "c" closes the loop b -> c -> b.
        let messages = vec![
            tree_msg("a", None),
            tree_msg("b", Some("a")),
            tree_msg("c", Some("b")),
            tree_msg("b", Some("c")),
        ];

        let depths = depths_within_timeout(messages);
        assert_eq!(depths["a"], 0);
        assert_eq!(depths["b"], 1);
        assert_eq!(depths["c"], 2);
    }

    #[test]
    fn test_calculate_depth_duplicate_rows_with_same_parent_keep_shallowest_depth() {
        let messages = vec![
            tree_msg("a", None),
            tree_msg("b", Some("a")),
            tree_msg("b", Some("a")),
            tree_msg("c", Some("b")),
            tree_msg("c", Some("b")),
        ];

        let depths = depths_within_timeout(messages);
        assert_eq!(depths.len(), 3);
        assert_eq!(depths["c"], 2);
    }

    #[test]
    fn test_parse_drops_duplicate_uuid_rows_keeping_first() {
        // First row wins, matching INSERT OR IGNORE on the indexed path.
        let file = write_temp_jsonl(&[
            r#"{"uuid":"a","parentUuid":null,"type":"user","sessionId":"s1","message":{"role":"user","content":"first a"}}"#,
            r#"{"uuid":"b","parentUuid":"a","type":"assistant","sessionId":"s1","message":{"role":"assistant","content":"first b"}}"#,
            r#"{"uuid":"c","parentUuid":"b","type":"user","sessionId":"s1","message":{"role":"user","content":"c"}}"#,
            r#"{"uuid":"b","parentUuid":"c","type":"assistant","sessionId":"s1","message":{"role":"assistant","content":"second b"}}"#,
        ]);

        let (_, messages, _) =
            ConversationIndexer::parse_conversation_file_raw(file.path()).unwrap();

        let uuids: Vec<&str> = messages.iter().map(|m| m.uuid.as_str()).collect();
        assert_eq!(uuids, vec!["a", "b", "c"]);
        assert_eq!(messages[1].content, "first b");
        assert_eq!(messages[1].parent_uuid.as_deref(), Some("a"));
    }

    #[test]
    fn test_mark_meta_conversations() {
        // Create a chain: user_ask -> assistant_uses_search -> user_followup
        // The assistant message uses conversation-search, so it and its ancestors should be marked.
        let mut messages = vec![
            Message {
                uuid: "u1".to_string(),
                parent_uuid: None,
                is_sidechain: false,
                timestamp: Some("2025-01-01T00:00:00Z".to_string()),
                message_type: "user".to_string(),
                content: "Find my old conversation about Rust".to_string(),
                session_id: Some("s1".to_string()),
                is_meta_conversation: false,
                model: None,
            },
            Message {
                uuid: "a1".to_string(),
                parent_uuid: Some("u1".to_string()),
                is_sidechain: false,
                timestamp: Some("2025-01-01T00:01:00Z".to_string()),
                message_type: "assistant".to_string(),
                content: "[Tool: Bash] ai-conversation-search search rust".to_string(),
                session_id: Some("s1".to_string()),
                is_meta_conversation: false,
                model: None,
            },
        ];

        let meta_uuids = ConversationIndexer::mark_meta_conversations(&mut messages);

        // Both messages should be marked as meta
        assert!(
            meta_uuids.contains("a1"),
            "assistant message should be meta"
        );
        assert!(meta_uuids.contains("u1"), "user ancestor should be meta");
        assert!(messages[0].is_meta_conversation);
        assert!(messages[1].is_meta_conversation);
    }

    #[test]
    fn test_decode_project_path() {
        // Non-existent path should return None
        let result = ConversationIndexer::decode_project_dir_name("nonexistent-path-xyz");
        assert!(result.is_none());

        // Empty and dash-only should return None
        assert!(ConversationIndexer::decode_project_dir_name("").is_none());
        assert!(ConversationIndexer::decode_project_dir_name("-").is_none());
    }

    #[test]
    fn test_parse_empty_file() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[]);

        let (summary, messages) = indexer.parse_conversation_file(file.path()).unwrap();
        assert!(summary.is_none());
        assert!(messages.is_empty());
    }

    #[test]
    fn test_parse_corrupt_lines() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"summary","summary":"test","leafUuid":"u2"}"#,
            r#"this is not valid json at all"#,
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"s1","message":{"role":"user","content":"Valid message"}}"#,
            r#"{"broken: json"#,
            r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"s1","message":{"role":"assistant","content":"Also valid"}}"#,
        ]);

        let (summary, messages) = indexer.parse_conversation_file(file.path()).unwrap();

        // Summary should be parsed
        assert!(summary.is_some());
        assert_eq!(summary.unwrap().summary.as_deref(), Some("test"));

        // Only valid message lines should be parsed (corrupt lines skipped)
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "Valid message");
        assert_eq!(messages[1].content, "Also valid");
    }

    #[test]
    fn test_parse_custom_title() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"uuid":"uuid1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sess1","message":{"role":"user","content":"Hello world"}}"#,
            r#"{"uuid":"uuid2","parentUuid":"uuid1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sess1","message":{"role":"assistant","content":"Hi!"}}"#,
            r#"{"type":"custom-title","customTitle":"My Custom Title"}"#,
        ]);

        let (meta, messages) = indexer.parse_conversation_file(file.path()).unwrap();
        assert_eq!(messages.len(), 2);

        let meta = meta.unwrap();
        assert!(meta.summary.is_none()); // no summary line
        assert_eq!(meta.custom_title.as_deref(), Some("My Custom Title"));
        assert_eq!(meta.first_user_message.as_deref(), Some("Hello world"));
    }

    #[test]
    fn test_parse_first_user_message_truncation() {
        let (_dir, indexer) = create_test_indexer();
        let long_message = "a".repeat(200);
        let line = format!(
            r#"{{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"s1","message":{{"role":"user","content":"{}"}}}}"#,
            long_message
        );
        let file = write_temp_jsonl(&[&line]);

        let (meta, _) = indexer.parse_conversation_file(file.path()).unwrap();
        let meta = meta.unwrap();
        assert_eq!(meta.first_user_message.as_ref().unwrap().len(), 100);
    }

    #[test]
    fn test_parse_no_summary_no_custom_title_has_first_user_message() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"s1","message":{"role":"user","content":"First question"}}"#,
            r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"s1","message":{"role":"assistant","content":"Answer"}}"#,
        ]);

        let (meta, _) = indexer.parse_conversation_file(file.path()).unwrap();
        let meta = meta.unwrap();
        assert!(meta.summary.is_none());
        assert!(meta.custom_title.is_none());
        assert_eq!(meta.first_user_message.as_deref(), Some("First question"));
    }

    /// Write a JSONL file inside `dir` and return its path. Unlike
    /// `write_temp_jsonl` this keeps the file in a real (named) directory so
    /// the indexer's project_path derivation has something to work with.
    fn write_jsonl_in_dir(dir: &std::path::Path, name: &str, lines: &[&str]) -> std::path::PathBuf {
        let path = dir.join(format!("{}.jsonl", name));
        let mut f = std::fs::File::create(&path).unwrap();
        for line in lines {
            writeln!(f, "{}", line).unwrap();
        }
        f.flush().unwrap();
        f.sync_all().unwrap();
        path
    }

    /// Phase 2-2 / 2-3 regression: Claude Code resume sessions re-emit parent
    /// messages with the same `message_uuid` under a new `session_id`. Without
    /// `INSERT OR IGNORE` the second indexing fails on PRIMARY KEY collision
    /// and (pre-fix) leaves an orphan conversations row. With the fix:
    ///   - both conversations rows exist
    ///   - duplicated messages stay attributed to the first session
    ///   - `message_count` reflects the actual COUNT(*) per session, not the
    ///     parsed JSONL length
    ///   - search content (FTS) for the new messages is reachable
    #[test]
    fn test_resume_session_with_shared_uuids() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db").to_string_lossy().to_string();
        let mut indexer = ConversationIndexer::new(&db_path, true).unwrap();

        let proj = dir.path();

        // Session A: 3 messages.
        let file_a = write_jsonl_in_dir(
            proj,
            "sessA",
            &[
                r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sessA","message":{"role":"user","content":"Initial question about pdf rendering"}}"#,
                r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sessA","message":{"role":"assistant","content":"Reply about pdf"}}"#,
                r#"{"uuid":"u3","parentUuid":"u2","isSidechain":false,"timestamp":"2025-01-15T10:02:00Z","type":"user","sessionId":"sessA","message":{"role":"user","content":"Follow-up in A"}}"#,
            ],
        );
        indexer.index_conversation(&file_a).unwrap();

        // Session B: a resume of A. It re-emits u1, u2, u3 (same UUIDs) and
        // appends two new messages u4, u5. The new messages contain the
        // distinctive token "devbox-needle" so we can verify they're FTS-able.
        let file_b = write_jsonl_in_dir(
            proj,
            "sessB",
            &[
                r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sessB","message":{"role":"user","content":"Initial question about pdf rendering"}}"#,
                r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sessB","message":{"role":"assistant","content":"Reply about pdf"}}"#,
                r#"{"uuid":"u3","parentUuid":"u2","isSidechain":false,"timestamp":"2025-01-15T10:02:00Z","type":"user","sessionId":"sessB","message":{"role":"user","content":"Follow-up in A"}}"#,
                r#"{"uuid":"u4","parentUuid":"u3","isSidechain":false,"timestamp":"2025-01-15T11:00:00Z","type":"user","sessionId":"sessB","message":{"role":"user","content":"devbox-needle question"}}"#,
                r#"{"uuid":"u5","parentUuid":"u4","isSidechain":false,"timestamp":"2025-01-15T11:01:00Z","type":"assistant","sessionId":"sessB","message":{"role":"assistant","content":"devbox-needle answer"}}"#,
            ],
        );
        indexer.index_conversation(&file_b).unwrap();

        let conn = indexer.connection();

        // Both conversations rows exist.
        let conv_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(conv_count, 2, "expected 2 conversation rows");

        // Duplicate UUIDs stayed attributed to A.
        let msgs_under_a: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = 'sessA'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let msgs_under_b: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = 'sessB'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(msgs_under_a, 3, "session A keeps its 3 original messages");
        assert_eq!(
            msgs_under_b, 2,
            "session B only owns the new u4, u5 after OR IGNORE"
        );

        // message_count reflects COUNT(*), not parsed JSONL length.
        let conv_a_count: i64 = conn
            .query_row(
                "SELECT message_count FROM conversations WHERE session_id = 'sessA'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let conv_b_count: i64 = conn
            .query_row(
                "SELECT message_count FROM conversations WHERE session_id = 'sessB'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(conv_a_count, 3);
        assert_eq!(
            conv_b_count, 2,
            "must NOT be 5 — INSERT OR IGNORE skipped u1-u3"
        );

        // FTS finds the new devbox-needle content.
        let fts_hit: i64 = conn
            .query_row(
                // Wrap in double-quotes because FTS5 treats `-` as the column
                // negation operator otherwise.
                r#"SELECT COUNT(*) FROM message_content_fts WHERE message_content_fts MATCH '"devbox-needle"'"#,
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            fts_hit >= 2,
            "FTS should find both u4 and u5 (got {})",
            fts_hit
        );

        // Both files have a sync_state entry.
        let sync_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM claude_code_sync_state", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(sync_count, 2);
    }

    /// Phase 2-1 regression: after a successful index, the conversations row,
    /// the messages rows, and the sync_state entry are all in place — and
    /// `conversations.message_count` equals the actual COUNT(*).
    /// This is the invariant that guarantees content search can find the
    /// session; it's broken when transaction atomicity is broken.
    #[test]
    fn test_index_creates_consistent_state() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db").to_string_lossy().to_string();
        let mut indexer = ConversationIndexer::new(&db_path, true).unwrap();

        let file = write_jsonl_in_dir(
            dir.path(),
            "session1",
            &[
                r#"{"uuid":"x1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sess1","message":{"role":"user","content":"hello"}}"#,
                r#"{"uuid":"x2","parentUuid":"x1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sess1","message":{"role":"assistant","content":"world"}}"#,
            ],
        );
        indexer.index_conversation(&file).unwrap();

        let conn = indexer.connection();

        // No orphans: every conv row's message_count matches its COUNT(*).
        let inconsistent: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (
                    SELECT c.session_id
                    FROM conversations c
                    LEFT JOIN messages m ON m.session_id = c.session_id
                    GROUP BY c.session_id
                    HAVING c.message_count != COUNT(m.message_uuid)
                 )",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            inconsistent, 0,
            "post-index DB must have no orphan/skewed rows"
        );

        // sync_state was written inside the same transaction.
        let sync_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM claude_code_sync_state WHERE file_path = ?",
                [file.to_string_lossy().as_ref()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sync_count, 1, "sync_state must be recorded on success");

        let conv_count: i64 = conn
            .query_row(
                "SELECT message_count FROM conversations WHERE session_id = 'sess1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(conv_count, 2);
    }

    /// Reverse-order indexing must NOT leave an empty `conversations` row
    /// behind. When session B (a resume of A) is indexed *before* A, all of
    /// B's UUIDs land in `messages` first. Then when A is indexed, its
    /// JSONL re-emits those same UUIDs, INSERT OR IGNORE skips them all,
    /// and `actual_count` is 0. We must drop the fresh conv row instead of
    /// keeping a ghost that's invisible to content search but shows up in
    /// `list`. The content for A is still searchable — it lives under B's
    /// session_id, which is the correct behavior given immutable messages.
    #[test]
    fn test_reverse_order_resume_drops_empty_conv_row() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db").to_string_lossy().to_string();
        let mut indexer = ConversationIndexer::new(&db_path, true).unwrap();

        // B (the resume) — index it FIRST.
        let file_b = write_jsonl_in_dir(
            dir.path(),
            "sessB_rev",
            &[
                r#"{"uuid":"r1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sessB_rev","message":{"role":"user","content":"shared content"}}"#,
                r#"{"uuid":"r2","parentUuid":"r1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sessB_rev","message":{"role":"assistant","content":"shared reply"}}"#,
                r#"{"uuid":"r3","parentUuid":"r2","isSidechain":false,"timestamp":"2025-01-15T10:02:00Z","type":"user","sessionId":"sessB_rev","message":{"role":"user","content":"shared followup"}}"#,
            ],
        );
        indexer.index_conversation(&file_b).unwrap();

        // A (the original) — same UUIDs, but indexed SECOND.
        let file_a = write_jsonl_in_dir(
            dir.path(),
            "sessA_rev",
            &[
                r#"{"uuid":"r1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sessA_rev","message":{"role":"user","content":"shared content"}}"#,
                r#"{"uuid":"r2","parentUuid":"r1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sessA_rev","message":{"role":"assistant","content":"shared reply"}}"#,
                r#"{"uuid":"r3","parentUuid":"r2","isSidechain":false,"timestamp":"2025-01-15T10:02:00Z","type":"user","sessionId":"sessA_rev","message":{"role":"user","content":"shared followup"}}"#,
            ],
        );
        indexer.index_conversation(&file_a).unwrap();

        let conn = indexer.connection();

        // Only B's conv row should exist — A's was dropped because actual_count == 0.
        let conv_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(conv_count, 1, "ghost A conv row must NOT remain");

        let sessa_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM conversations WHERE session_id = 'sessA_rev'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sessa_exists, 0);

        let sessb_count: i64 = conn
            .query_row(
                "SELECT message_count FROM conversations WHERE session_id = 'sessB_rev'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sessb_count, 3);

        // sync_state for A's file IS recorded so we don't re-parse it forever.
        let sync_a: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM claude_code_sync_state WHERE file_path = ?",
                [file_a.to_string_lossy().as_ref()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            sync_a, 1,
            "sync_state must be written even when conv row is dropped"
        );

        // Invariant: no orphan / no skewed rows.
        let inconsistent: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (
                    SELECT c.session_id FROM conversations c
                    LEFT JOIN messages m ON m.session_id = c.session_id
                    GROUP BY c.session_id
                    HAVING c.message_count != COUNT(m.message_uuid)
                 )",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inconsistent, 0);
    }

    /// Re-indexing the same file with the same mtime must be a no-op:
    /// the mtime check at the top of `index_conversation` should short-circuit
    /// before opening any transaction. Regression guard for the sync_state
    /// fast-path.
    #[test]
    fn test_reindex_same_file_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db").to_string_lossy().to_string();
        let mut indexer = ConversationIndexer::new(&db_path, true).unwrap();

        let file = write_jsonl_in_dir(
            dir.path(),
            "session1",
            &[
                r#"{"uuid":"y1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sess1","message":{"role":"user","content":"hi"}}"#,
                r#"{"uuid":"y2","parentUuid":"y1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"sess1","message":{"role":"assistant","content":"hello"}}"#,
            ],
        );

        indexer.index_conversation(&file).unwrap();
        // Snapshot indexed_at to detect whether the second call updated the row.
        let first_indexed_at: String = indexer
            .connection()
            .query_row(
                "SELECT indexed_at FROM conversations WHERE session_id = 'sess1'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        // SQLite CURRENT_TIMESTAMP has 1-second resolution; sleep enough to
        // make any UPDATE observable.
        std::thread::sleep(std::time::Duration::from_millis(1100));

        // Second index of the same file: mtime unchanged, must be a no-op.
        indexer.index_conversation(&file).unwrap();

        let conn = indexer.connection();
        let msg_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = 'sess1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(msg_count, 2, "must not duplicate messages on re-index");

        let second_indexed_at: String = conn
            .query_row(
                "SELECT indexed_at FROM conversations WHERE session_id = 'sess1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            first_indexed_at, second_indexed_at,
            "no-op re-index must NOT bump indexed_at (mtime fast-path)"
        );
    }

    /// UPDATE path: existing session, file grew with new messages on disk.
    /// Verifies the "incremental append" branch (existing conv row found,
    /// new messages diffed via existing_uuids set) and that message_count
    /// reflects the new total via COUNT(*).
    #[test]
    fn test_reindex_file_grew_updates_incrementally() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db").to_string_lossy().to_string();
        let mut indexer = ConversationIndexer::new(&db_path, true).unwrap();

        let path = dir.path().join("grow.jsonl");

        // First write: 2 messages.
        {
            let mut f = std::fs::File::create(&path).unwrap();
            writeln!(f, r#"{{"uuid":"g1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"grow","message":{{"role":"user","content":"q1"}}}}"#).unwrap();
            writeln!(f, r#"{{"uuid":"g2","parentUuid":"g1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"grow","message":{{"role":"assistant","content":"a1"}}}}"#).unwrap();
            f.sync_all().unwrap();
        }
        indexer.index_conversation(&path).unwrap();

        // Wait a beat then append 2 more messages and bump mtime.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f, r#"{{"uuid":"g3","parentUuid":"g2","isSidechain":false,"timestamp":"2025-01-15T10:02:00Z","type":"user","sessionId":"grow","message":{{"role":"user","content":"q2"}}}}"#).unwrap();
            writeln!(f, r#"{{"uuid":"g4","parentUuid":"g3","isSidechain":false,"timestamp":"2025-01-15T10:03:00Z","type":"assistant","sessionId":"grow","message":{{"role":"assistant","content":"a2"}}}}"#).unwrap();
            f.sync_all().unwrap();
        }

        indexer.index_conversation(&path).unwrap();

        let conn = indexer.connection();
        let msg_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = 'grow'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            msg_count, 4,
            "all 4 messages must be present after grow + reindex"
        );

        let conv_count: i64 = conn
            .query_row(
                "SELECT message_count FROM conversations WHERE session_id = 'grow'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            conv_count, 4,
            "message_count must match COUNT(*) post-update"
        );

        // Invariant: no orphans, no skew.
        let inconsistent: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (
                    SELECT c.session_id FROM conversations c
                    LEFT JOIN messages m ON m.session_id = c.session_id
                    GROUP BY c.session_id
                    HAVING c.message_count != COUNT(m.message_uuid)
                 )",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inconsistent, 0);
    }

    /// Phase 2-4 regression: `repair_orphan_conversations` cleans up rows left
    /// behind by the pre-0.12.1 bug (conversations row with message_count > 0
    /// but no messages) and removes the matching sync_state entry so the file
    /// will be re-parsed.
    #[test]
    fn test_repair_orphan_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db").to_string_lossy().to_string();
        let mut indexer = ConversationIndexer::new(&db_path, true).unwrap();

        // Index one healthy session so we have a non-orphan to leave alone.
        let healthy = write_jsonl_in_dir(
            dir.path(),
            "healthy",
            &[
                r#"{"uuid":"h1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"healthy","message":{"role":"user","content":"keep me"}}"#,
            ],
        );
        indexer.index_conversation(&healthy).unwrap();

        // Manually inject orphans that mimic the pre-fix bug.
        let orphan_file = dir
            .path()
            .join("orphan1.jsonl")
            .to_string_lossy()
            .to_string();
        let conn = indexer.connection();
        conn.execute(
            "INSERT INTO conversations (session_id, project_path, conversation_file, conversation_summary, first_message_at, last_message_at, message_count) VALUES (?, ?, ?, ?, ?, ?, ?)",
            rusqlite::params!["orphan1", "/p", &orphan_file, "ghost", "2025-01-01T00:00:00Z", "2025-01-01T00:00:00Z", 42_i64],
        ).unwrap();
        conn.execute(
            "INSERT INTO claude_code_sync_state (file_path, mtime) VALUES (?, ?)",
            rusqlite::params![&orphan_file, 1234567890.0_f64],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations (session_id, project_path, conversation_file, conversation_summary, first_message_at, last_message_at, message_count) VALUES (?, ?, ?, ?, ?, ?, ?)",
            rusqlite::params!["orphan2", "/p", "/tmp/nofile.jsonl", "ghost2", "2025-01-01T00:00:00Z", "2025-01-01T00:00:00Z", 7_i64],
        ).unwrap();

        // Sanity: 3 conversations now (1 healthy + 2 orphans).
        let pre: i64 = conn
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pre, 3);

        let repaired = indexer.repair_orphan_conversations().unwrap();
        assert_eq!(repaired, 2);

        let conn = indexer.connection();
        let post: i64 = conn
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(post, 1, "only the healthy row should remain");

        // sync_state for the orphan file should be gone (so re-index will re-parse).
        let sync_orphan: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM claude_code_sync_state WHERE file_path = ?",
                [&orphan_file],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sync_orphan, 0);

        // Calling repair again is a no-op.
        assert_eq!(indexer.repair_orphan_conversations().unwrap(), 0);
    }

    // ---- claude-mem observer skip tests ----

    const OBSERVER_JSONL: &[&str] = &[
        r#"{"uuid":"o1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"obs1","message":{"role":"user","content":"<observed_from_primary_session>   <what_happened>Read</what_happened> </observed_from_primary_session>"}}"#,
        r#"{"uuid":"o2","parentUuid":"o1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","type":"assistant","sessionId":"obs1","message":{"role":"assistant","content":"<observation><type>discovery</type></observation>"}}"#,
    ];

    fn count_messages(indexer: &ConversationIndexer) -> i64 {
        indexer
            .connection()
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn test_indexer_skips_observer_conversation() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(dir.path(), "observer", OBSERVER_JSONL);

        indexer.index_conversation(&file).unwrap();

        assert_eq!(count_messages(&indexer), 0);
    }

    #[test]
    fn test_indexer_records_sync_state_for_skipped_observer() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(dir.path(), "observer", OBSERVER_JSONL);

        indexer.index_conversation(&file).unwrap();

        // Without this row every run would re-parse the transcript in full.
        let stamped: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM claude_code_sync_state WHERE file_path = ?",
                [file.to_string_lossy().as_ref()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stamped, 1);
    }

    // ---- OpenCode claude-agent transcript skip tests ----

    /// The fields OpenCode's claude-agent provider leaves on the transport rows.
    /// `entrypoint` is the marker that separates these from a real Claude Code session.
    const OPENCODE_JSONL: &[&str] = &[
        r#"{"uuid":"oc1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","entrypoint":"opencode","type":"user","sessionId":"oc-claude-1","message":{"role":"user","content":"opencodeunique review-companion の修正ってやったっけ？"}}"#,
        r#"{"uuid":"oc2","parentUuid":"oc1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","entrypoint":"opencode","type":"assistant","sessionId":"oc-claude-1","message":{"role":"assistant","content":"opencodeunique まだ実装されていません。"}}"#,
    ];

    #[test]
    fn test_parse_captures_opencode_entrypoint() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(OPENCODE_JSONL);

        let (meta, messages) = indexer.parse_conversation_file(file.path()).unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(
            meta.and_then(|meta| meta.entrypoint).as_deref(),
            Some("opencode")
        );
    }

    #[test]
    fn test_indexer_skips_opencode_claude_agent_transcript() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(dir.path(), "opencode", OPENCODE_JSONL);

        indexer.index_conversation(&file).unwrap();

        assert_eq!(count_messages(&indexer), 0);
        let conversations: i64 = indexer
            .connection()
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(conversations, 0);
        // Stamped like the other skips, or every run parses the file again.
        assert_eq!(sync_state_rows(&indexer, &file), 1);

        // Idempotent: the stamped file is skipped before parsing, not re-deleted.
        indexer.index_conversation(&file).unwrap();
        assert_eq!(count_messages(&indexer), 0);
    }

    #[test]
    fn test_indexer_removes_existing_duplicate_for_opencode_transcript() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(dir.path(), "opencode", OPENCODE_JSONL);
        let file_string = file.to_string_lossy().to_string();

        // The duplicate an older version wrote.
        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, conversation_file, message_count, source) VALUES ('oc-claude-1', '/proj', ?, 1, 'claude_code')",
                [&file_string],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO messages (message_uuid, session_id, timestamp, message_type, project_path, conversation_file, full_content) VALUES ('oc1', 'oc-claude-1', '2025-01-15T10:00:00Z', 'user', '/proj', ?, 'opencodeunique question')",
                [&file_string],
            )
            .unwrap();

        // Control: an unrelated Claude Code conversation must survive.
        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, conversation_file, message_count, source) VALUES ('control-session', '/proj', '/tmp/control.jsonl', 1, 'claude_code')",
                [],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO messages (message_uuid, session_id, timestamp, message_type, project_path, conversation_file, full_content) VALUES ('control-1', 'control-session', '2025-01-15T10:00:00Z', 'user', '/proj', '/tmp/control.jsonl', 'controlunique question')",
                [],
            )
            .unwrap();

        // Control: an OpenCode conversation that happens to use the same path must
        // survive the source filter.
        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, conversation_file, message_count, source) VALUES ('oc:ses_opencode', '/proj', ?, 1, 'opencode')",
                [&file_string],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO messages (message_uuid, session_id, timestamp, message_type, project_path, conversation_file, full_content) VALUES ('oc-msg', 'oc:ses_opencode', '2025-01-15T10:00:00Z', 'user', '/proj', ?, 'opencodesourceunique question')",
                [&file_string],
            )
            .unwrap();

        // Populate the bigram index so the delete trigger has something to remove.
        crate::schema::drain_bigram_pending(indexer.connection()).unwrap();
        let deleted_rowid: i64 = indexer
            .connection()
            .query_row(
                "SELECT rowid FROM messages WHERE message_uuid = 'oc1'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        indexer.index_conversation(&file).unwrap();

        // The duplicate is gone; both controls survive.
        assert_eq!(count_messages(&indexer), 2);
        let conversations: i64 = indexer
            .connection()
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(conversations, 2);
        let duplicate_left: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM conversations WHERE session_id = 'oc-claude-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(duplicate_left, 0);

        // The FTS delete trigger must remove the duplicate's postings too; a
        // control phrase proves the test is not passing because FTS is empty.
        let fts = |query: &str| -> i64 {
            indexer
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM message_content_fts WHERE message_content_fts MATCH ?",
                    [query],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(fts("opencodeunique"), 0);
        assert_eq!(fts("controlunique"), 1);
        assert_eq!(fts("opencodesourceunique"), 1);

        let deleted_bigram: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM message_content_bigram_fts WHERE rowid = ?",
                [deleted_rowid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(deleted_bigram, 0);

        // No bigram work may point at a row that no longer exists.
        let stranded_bigram: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM message_bigram_pending WHERE msg_rowid NOT IN (SELECT rowid FROM messages)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stranded_bigram, 0);
    }

    #[test]
    fn test_remove_duplicate_finds_conversation_at_an_older_path() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(dir.path(), "opencode-moved", OPENCODE_JSONL);

        // The row was indexed when the transcript lived under another path.
        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, conversation_file, message_count, source) VALUES ('oc-claude-1', '/old', '/old/opencode.jsonl', 1, 'claude_code')",
                [],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO messages (message_uuid, session_id, timestamp, message_type, project_path, conversation_file, full_content) VALUES ('oc1', 'oc-claude-1', '2025-01-15T10:00:00Z', 'user', '/old', '/old/opencode.jsonl', 'opencodeunique question')",
                [],
            )
            .unwrap();

        indexer.index_conversation(&file).unwrap();

        assert_eq!(count_messages(&indexer), 0);
        let conversations: i64 = indexer
            .connection()
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(conversations, 0);
    }

    /// A resume file can carry messages from the session it resumed. That session
    /// already has its own conversation row elsewhere; deleting the duplicate must
    /// not take its messages with it.
    #[test]
    fn test_remove_duplicate_keeps_sessions_shared_with_another_conversation() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(
            dir.path(),
            "opencode-resume",
            &[
                r#"{"uuid":"oc1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","entrypoint":"opencode","type":"user","sessionId":"oc-claude-1","message":{"role":"user","content":"opencodeunique question"}}"#,
                r#"{"uuid":"shared1","parentUuid":"oc1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","entrypoint":"opencode","type":"assistant","sessionId":"shared-session","message":{"role":"assistant","content":"sharedunique answer"}}"#,
            ],
        );
        let file_string = file.to_string_lossy().to_string();

        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, conversation_file, message_count, source) VALUES ('oc-claude-1', '/proj', ?, 1, 'claude_code')",
                [&file_string],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, conversation_file, message_count, source) VALUES ('shared-session', '/proj', '/tmp/real.jsonl', 1, 'claude_code')",
                [],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO messages (message_uuid, session_id, timestamp, message_type, project_path, conversation_file, full_content) VALUES ('shared1', 'shared-session', '2025-01-15T10:01:00Z', 'assistant', '/proj', '/tmp/real.jsonl', 'sharedunique answer')",
                [],
            )
            .unwrap();

        indexer.index_conversation(&file).unwrap();

        let shared_conversations: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM conversations WHERE session_id = 'shared-session'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(shared_conversations, 1);
        let shared_messages: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = 'shared-session'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(shared_messages, 1);
        // The duplicate itself must still go.
        let duplicate_conversations: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM conversations WHERE session_id = 'oc-claude-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(duplicate_conversations, 0);
    }

    /// If the owner's conversation row points at another file that still exists,
    /// that row is a real Claude Code session. Do not delete it by id.
    #[test]
    fn test_remove_duplicate_keeps_owner_at_another_existing_file() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(dir.path(), "opencode-skip", OPENCODE_JSONL);
        let real_file = write_jsonl_in_dir(dir.path(), "real", OPENCODE_JSONL);
        let real_string = real_file.to_string_lossy().to_string();

        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, conversation_file, message_count, source) VALUES ('oc-claude-1', '/proj', ?, 1, 'claude_code')",
                [&real_string],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO messages (message_uuid, session_id, timestamp, message_type, project_path, conversation_file, full_content) VALUES ('oc1', 'oc-claude-1', '2025-01-15T10:00:00Z', 'user', '/proj', ?, 'opencodeunique question')",
                [&real_string],
            )
            .unwrap();

        indexer.index_conversation(&file).unwrap();

        let conversations: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM conversations WHERE session_id = 'oc-claude-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(conversations, 1);
        assert_eq!(count_messages(&indexer), 1);
    }

    /// Messages from a second session in a resume file have no conversation row of
    /// their own. They are part of the duplicate and must be removed with it.
    #[test]
    fn test_remove_duplicate_deletes_orphan_session_messages() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(
            dir.path(),
            "opencode-orphan",
            &[
                r#"{"uuid":"oc1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","entrypoint":"opencode","type":"user","sessionId":"oc-claude-1","message":{"role":"user","content":"opencodeunique question"}}"#,
                r#"{"uuid":"orphan1","parentUuid":"oc1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","entrypoint":"opencode","type":"assistant","sessionId":"orphan-session","message":{"role":"assistant","content":"orphanunique answer"}}"#,
            ],
        );
        let file_string = file.to_string_lossy().to_string();

        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, conversation_file, message_count, source) VALUES ('oc-claude-1', '/proj', ?, 1, 'claude_code')",
                [&file_string],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO messages (message_uuid, session_id, timestamp, message_type, project_path, conversation_file, full_content) VALUES ('orphan1', 'orphan-session', '2025-01-15T10:01:00Z', 'assistant', '/proj', ?, 'orphanunique answer')",
                [&file_string],
            )
            .unwrap();

        indexer.index_conversation(&file).unwrap();

        let orphan_messages: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = 'orphan-session'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_messages, 0);
    }

    #[test]
    fn test_indexer_indexes_cli_entrypoint() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(
            dir.path(),
            "cli",
            &[
                r#"{"uuid":"c1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","entrypoint":"cli","type":"user","sessionId":"cli-session","message":{"role":"user","content":"real claude code question"}}"#,
                r#"{"uuid":"c2","parentUuid":"c1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","entrypoint":"cli","type":"assistant","sessionId":"cli-session","message":{"role":"assistant","content":"real claude code answer"}}"#,
            ],
        );

        indexer.index_conversation(&file).unwrap();

        assert_eq!(count_messages(&indexer), 2);
        let conversations: i64 = indexer
            .connection()
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(conversations, 1);
    }

    #[test]
    fn test_parse_entrypoint_only_file_sets_meta() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"type":"queue-operation","entrypoint":"opencode","sessionId":"oc-only"}"#,
        ]);

        let (meta, messages) = indexer.parse_conversation_file(file.path()).unwrap();

        assert!(messages.is_empty());
        assert_eq!(
            meta.and_then(|meta| meta.entrypoint).as_deref(),
            Some("opencode")
        );
    }

    #[test]
    fn test_parse_entrypoint_on_later_line_is_captured() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"later","message":{"role":"user","content":"first line has no entrypoint"}}"#,
            r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","entrypoint":"opencode","type":"assistant","sessionId":"later","message":{"role":"assistant","content":"second line does"}}"#,
        ]);

        let (meta, messages) = indexer.parse_conversation_file(file.path()).unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(
            meta.and_then(|meta| meta.entrypoint).as_deref(),
            Some("opencode")
        );
    }

    /// A transcript belongs to the harness that created it. One of the real
    /// duplicates starts as `sdk-ts` and mentions `opencode` only later; deleting
    /// that file would remove a real Claude Agent session, so first entrypoint wins.
    #[test]
    fn test_first_entrypoint_wins_over_later_opencode() {
        let (_dir, indexer) = create_test_indexer();
        let file = write_temp_jsonl(&[
            r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","entrypoint":"sdk-ts","type":"user","sessionId":"mixed","message":{"role":"user","content":"started under sdk-ts"}}"#,
            r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","entrypoint":"opencode","type":"assistant","sessionId":"mixed","message":{"role":"assistant","content":"opencode appears later"}}"#,
        ]);

        let (meta, messages) = indexer.parse_conversation_file(file.path()).unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(
            meta.and_then(|meta| meta.entrypoint).as_deref(),
            Some("sdk-ts")
        );
    }

    #[test]
    fn test_indexer_keeps_mixed_entrypoint_transcript() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(
            dir.path(),
            "mixed",
            &[
                r#"{"uuid":"u1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","entrypoint":"sdk-ts","type":"user","sessionId":"mixed","message":{"role":"user","content":"started under sdk-ts"}}"#,
                r#"{"uuid":"u2","parentUuid":"u1","isSidechain":false,"timestamp":"2025-01-15T10:01:00Z","entrypoint":"opencode","type":"assistant","sessionId":"mixed","message":{"role":"assistant","content":"opencode appears later"}}"#,
            ],
        );

        indexer.index_conversation(&file).unwrap();

        assert_eq!(count_messages(&indexer), 2);
    }

    /// The real cleanup path: a stamped file is skipped until `--force`. A
    /// duplicate must not survive a plain run, and must disappear under force.
    #[test]
    fn test_force_rechecks_stamped_opencode_transcript() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(dir.path(), "opencode-stamped", OPENCODE_JSONL);
        let file_string = file.to_string_lossy().to_string();
        let mtime = file
            .metadata()
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();

        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, conversation_file, message_count, source) VALUES ('oc-claude-1', '/proj', ?, 1, 'claude_code')",
                [&file_string],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO messages (message_uuid, session_id, timestamp, message_type, project_path, conversation_file, full_content) VALUES ('oc1', 'oc-claude-1', '2025-01-15T10:00:00Z', 'user', '/proj', ?, 'opencodeunique question')",
                [&file_string],
            )
            .unwrap();
        indexer
            .connection()
            .execute(
                "INSERT INTO claude_code_sync_state (file_path, mtime) VALUES (?, ?)",
                rusqlite::params![file_string, mtime],
            )
            .unwrap();

        // Unchanged and unstamped? It is stamped, so the mtime check returns early.
        indexer.index_conversation(&file).unwrap();
        assert_eq!(count_messages(&indexer), 1);

        indexer.set_force(true);
        indexer.index_conversation(&file).unwrap();
        assert_eq!(count_messages(&indexer), 0);
    }

    fn sync_state_rows(indexer: &ConversationIndexer, file: &Path) -> i64 {
        indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM claude_code_sync_state WHERE file_path = ?",
                [file.to_string_lossy().as_ref()],
                |r| r.get(0),
            )
            .unwrap()
    }

    // `status` compares sync_state rows with files on disk. A transcript the indexer
    // deliberately leaves out must still be stamped, or it reads as "not indexed" forever
    // and is fully re-parsed on every run.

    #[test]
    fn test_indexer_records_sync_state_for_transcript_without_messages() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(
            dir.path(),
            "empty",
            &[r#"{"type":"custom-title","customTitle":"t"}"#],
        );

        indexer.index_conversation(&file).unwrap();

        assert_eq!(sync_state_rows(&indexer, &file), 1);
    }

    #[test]
    fn test_indexer_records_sync_state_for_skipped_summarizer() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(
            dir.path(),
            "summarizer",
            &[
                r#"{"uuid":"u1","parentUuid":null,"type":"user","sessionId":"sum1","message":{"role":"user","content":"Summarize this conversation"}}"#,
                r#"{"uuid":"u2","parentUuid":"u1","type":"assistant","sessionId":"sum1","message":{"role":"assistant","content":"ok"}}"#,
            ],
        );

        indexer.index_conversation(&file).unwrap();

        assert_eq!(count_messages(&indexer), 0);
        assert_eq!(sync_state_rows(&indexer, &file), 1);
    }

    #[test]
    fn test_indexer_records_sync_state_for_transcript_without_session_id() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(
            dir.path(),
            "nosession",
            &[
                r#"{"uuid":"u1","parentUuid":null,"type":"user","message":{"role":"user","content":"hello"}}"#,
            ],
        );

        indexer.index_conversation(&file).unwrap();

        assert_eq!(count_messages(&indexer), 0);
        assert_eq!(sync_state_rows(&indexer, &file), 1);
    }

    #[test]
    fn test_resolve_repo_root_ignores_null_cached_by_other_indexer() {
        // Codex/OpenCode used to cache NULL for non-git paths. The Claude path must
        // re-resolve instead of returning that NULL after the directory became a repo.
        let (dir, indexer) = create_test_indexer();
        let repo = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(repo.path())
            .status()
            .expect("git must be installed to run this test");
        assert!(status.success());
        let repo_path = repo
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let encoded = repo_path.replace(['/', '.'], "-");
        let project_dir = dir.path().join(&encoded);
        std::fs::create_dir_all(&project_dir).unwrap();
        let conv_file = project_dir.join("s.jsonl");
        std::fs::write(&conv_file, "").unwrap();

        indexer
            .connection()
            .execute(
                "INSERT INTO repo_root_cache (project_path, repo_root) VALUES (?, NULL)",
                [&repo_path],
            )
            .unwrap();

        let resolved = indexer.resolve_repo_root(&repo_path, Some(&conv_file.to_string_lossy()));
        assert_eq!(resolved, Some(repo_path));
    }

    fn git_init_canonical(dir: &Path) -> String {
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(dir)
            .status()
            .expect("git must be installed to run this test");
        assert!(status.success());
        dir.canonicalize().unwrap().to_string_lossy().to_string()
    }

    fn insert_conversation_row(
        indexer: &ConversationIndexer,
        session_id: &str,
        source: &str,
        project_path: &str,
        repo_root: Option<&str>,
        conversation_file: &str,
    ) {
        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, repo_root, conversation_file, message_count, source) VALUES (?, ?, ?, ?, 0, ?)",
                rusqlite::params![session_id, project_path, repo_root, conversation_file, source],
            )
            .unwrap();
    }

    fn repo_root_of(indexer: &ConversationIndexer, session_id: &str) -> Option<String> {
        indexer
            .connection()
            .query_row(
                "SELECT repo_root FROM conversations WHERE session_id = ?",
                [session_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn test_backfill_repo_roots_resolves_codex_row_by_project_path() {
        let (dir, indexer) = create_test_indexer();
        let repo = tempfile::tempdir().unwrap();
        let repo_path = git_init_canonical(repo.path());
        // A rollout-style location whose parent dir name decodes to nothing, so only
        // the project_path can lead to the repo.
        let rollout_dir = dir.path().join("17");
        std::fs::create_dir_all(&rollout_dir).unwrap();
        let rollout = rollout_dir.join("rollout-x.jsonl");
        insert_conversation_row(
            &indexer,
            "cx_1",
            "codex",
            &repo_path,
            None,
            &rollout.to_string_lossy(),
        );

        let updated = indexer.backfill_repo_roots().unwrap();

        assert_eq!(updated, 1);
        assert_eq!(repo_root_of(&indexer, "cx_1"), Some(repo_path));
    }

    #[test]
    fn test_backfill_repo_roots_resolves_claude_row_from_project_dir() {
        let (dir, indexer) = create_test_indexer();
        let repo = tempfile::tempdir().unwrap();
        let repo_path = git_init_canonical(repo.path());
        let project_dir = dir.path().join(repo_path.replace(['/', '.'], "-"));
        std::fs::create_dir_all(&project_dir).unwrap();
        let conv_file = project_dir.join("s.jsonl");
        insert_conversation_row(
            &indexer,
            "cc_1",
            "claude_code",
            &repo_path,
            None,
            &conv_file.to_string_lossy(),
        );

        let updated = indexer.backfill_repo_roots().unwrap();

        assert_eq!(updated, 1);
        assert_eq!(repo_root_of(&indexer, "cc_1"), Some(repo_path));
    }

    #[test]
    fn test_backfill_repo_roots_claude_miss_in_one_dir_does_not_hide_another_dir() {
        let (dir, indexer) = create_test_indexer();
        let repo = tempfile::tempdir().unwrap();
        let repo_path = git_init_canonical(repo.path());
        let undecodable = dir.path().join("-no-such-dir-xyz").join("a.jsonl");
        let project_dir = dir.path().join(repo_path.replace(['/', '.'], "-"));
        std::fs::create_dir_all(&project_dir).unwrap();
        let decodable = project_dir.join("b.jsonl");
        // Inserted first so it is resolved first and its miss would be memoized.
        insert_conversation_row(
            &indexer,
            "cc_a",
            "claude_code",
            &repo_path,
            None,
            &undecodable.to_string_lossy(),
        );
        insert_conversation_row(
            &indexer,
            "cc_b",
            "claude_code",
            &repo_path,
            None,
            &decodable.to_string_lossy(),
        );

        indexer.backfill_repo_roots().unwrap();

        assert_eq!(repo_root_of(&indexer, "cc_b"), Some(repo_path));
    }

    #[test]
    fn test_backfill_repo_roots_leaves_unresolvable_and_resolved_rows_alone() {
        let (dir, indexer) = create_test_indexer();
        let plain = tempfile::tempdir().unwrap();
        let plain_path = plain
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let missing = plain.path().join("gone").to_string_lossy().to_string();
        let unrelated = dir.path().join("17").join("r.jsonl");
        let unrelated = unrelated.to_string_lossy();

        insert_conversation_row(
            &indexer,
            "oc_plain",
            "opencode",
            &plain_path,
            None,
            &unrelated,
        );
        insert_conversation_row(
            &indexer,
            "oc_missing",
            "opencode",
            &missing,
            None,
            &unrelated,
        );
        insert_conversation_row(
            &indexer,
            "oc_set",
            "opencode",
            &plain_path,
            Some("/kept/as/is"),
            &unrelated,
        );
        // Claude row whose project dir name cannot be decoded: its project_path came from
        // the sessions-index.json fallback, and the lookup only uses the decoded name, so
        // staying NULL is the intended outcome.
        let repo = tempfile::tempdir().unwrap();
        let repo_path = git_init_canonical(repo.path());
        let undecodable = dir.path().join("-no-such-dir-xyz").join("s.jsonl");
        insert_conversation_row(
            &indexer,
            "cc_undecodable",
            "claude_code",
            &repo_path,
            None,
            &undecodable.to_string_lossy(),
        );

        let updated = indexer.backfill_repo_roots().unwrap();

        assert_eq!(updated, 0);
        assert_eq!(repo_root_of(&indexer, "oc_plain"), None);
        assert_eq!(repo_root_of(&indexer, "oc_missing"), None);
        assert_eq!(
            repo_root_of(&indexer, "oc_set"),
            Some("/kept/as/is".to_string())
        );
        assert_eq!(repo_root_of(&indexer, "cc_undecodable"), None);
    }

    #[test]
    fn test_indexer_indexes_observer_when_env_set() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(dir.path(), "observer", OBSERVER_JSONL);

        indexer.set_index_observer(true);
        indexer.index_conversation(&file).unwrap();

        assert_eq!(count_messages(&indexer), 2);
    }

    #[test]
    fn test_count_conversation_files_matches_scan_skip_rules() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("-Users-me-repo");
        let observer = root.path().join("-Users-me--claude-mem-observer-sessions");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&observer).unwrap();
        for name in ["a.jsonl", "b.jsonl", "agent-x.jsonl", "notes.txt"] {
            std::fs::write(project.join(name), "").unwrap();
        }
        std::fs::write(observer.join("o.jsonl"), "").unwrap();
        let dirs = [root.path().to_path_buf()];

        assert_eq!(count_conversation_files(&dirs, false), 2);
        assert_eq!(count_conversation_files(&dirs, true), 3);
    }

    /// Path-based and marker-based detection must agree, since the scan-time check
    /// (directory name) and the parse-time check (first user message) are independent.
    #[test]
    fn test_observer_project_dir_name_matches_encoded_paths() {
        assert!(is_observer_project_dir_name(
            "-Users-yoshiki-kadono--claude-mem-observer-sessions"
        ));
        assert!(is_observer_project_dir_name(
            "-mnt-host-users--claude-mem-observer-sessions"
        ));
        assert!(!is_observer_project_dir_name("-Users-someone-myproject"));
        // A project literally named "...observer-sessions" without the claude-mem
        // segment must stay indexed.
        assert!(!is_observer_project_dir_name(
            "-Users-someone-observer-sessions"
        ));
    }

    const NORMAL_JSONL: &[&str] = &[
        r#"{"uuid":"n1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sess1","message":{"role":"user","content":"how do I fix the deploy"}}"#,
    ];

    /// Build a projects root holding one observer-named directory and one ordinary one.
    /// The observer name is derived from the constant so a change to it cannot leave the
    /// test passing vacuously.
    fn projects_root_with_observer_dir(
    ) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();

        let observer_dir = root
            .path()
            .join(format!("-Users-x{}", OBSERVER_PROJECT_DIR_SUFFIX));
        std::fs::create_dir_all(&observer_dir).unwrap();
        let observer_file = write_jsonl_in_dir(&observer_dir, "obs1", OBSERVER_JSONL);

        let normal_dir = root.path().join("-Users-x-myproject");
        std::fs::create_dir_all(&normal_dir).unwrap();
        let normal_file = write_jsonl_in_dir(&normal_dir, "sess1", NORMAL_JSONL);

        (root, observer_file, normal_file)
    }

    /// The directory-name skip has to hold on its own.
    ///
    /// Asserting on the scan output rather than on what ends up in the database: the
    /// per-file marker check in `do_index_conversation` would swallow these transcripts
    /// anyway, so a database-level assertion passes even when this skip is broken. The
    /// symptom of that breakage is not wrong data, it is parsing tens of thousands of
    /// files for nothing -- a regression nothing else would catch.
    #[test]
    fn test_scan_skips_observer_project_directory() {
        let (root, observer_file, normal_file) = projects_root_with_observer_dir();
        let (_dir, mut indexer) = create_test_indexer();

        let found = indexer.scan_project_dirs(&[root.path().to_path_buf()], None);

        assert!(
            found.contains(&normal_file),
            "ordinary project must still be scanned, got {:?}",
            found
        );
        assert!(
            !found.contains(&observer_file),
            "observer project directory must be skipped by name, got {:?}",
            found
        );
    }

    /// The escape hatch has to reach the directory skip too, not just the marker check.
    #[test]
    fn test_scan_includes_observer_directory_when_enabled() {
        let (root, observer_file, _normal_file) = projects_root_with_observer_dir();
        let (_dir, mut indexer) = create_test_indexer();
        indexer.set_index_observer(true);

        let found = indexer.scan_project_dirs(&[root.path().to_path_buf()], None);

        assert!(found.contains(&observer_file));
    }

    /// Run both observer detectors over one transcript.
    ///
    /// Returns `(transcript_order_says, timestamp_order_says)`:
    /// `is_observer_conversation` (scan time, first user message in transcript order) and
    /// `OBSERVER_SESSION_SELECT_SQL` (prune time, earliest user message by timestamp).
    fn both_observer_detectors(lines: &[&str]) -> (bool, bool) {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(dir.path(), "s1", lines);

        let (_meta, messages) = indexer.parse_conversation_file(&file).unwrap();
        let transcript_order = summarization::is_observer_conversation(&messages);

        indexer.set_index_observer(true);
        indexer.index_conversation(&file).unwrap();
        let timestamp_order = indexer.count_observer_sessions().unwrap() == 1;

        (transcript_order, timestamp_order)
    }

    const MARKER_CONTENT: &str =
        "<observed_from_primary_session><what_happened>Read</what_happened></observed_from_primary_session>";

    fn user_line(uuid: &str, parent: &str, ts: &str, content: &str) -> String {
        format!(
            r#"{{"uuid":"{}","parentUuid":{},"isSidechain":false,"timestamp":"{}","type":"user","sessionId":"s1","message":{{"role":"user","content":"{}"}}}}"#,
            uuid, parent, ts, content
        )
    }

    /// The two detectors disagree when a transcript is not timestamp-sorted, which is what
    /// resumed sessions and sidechains produce. This characterises the *safe* direction.
    ///
    /// They cannot simply be aligned: `messages` stores `depth` (distance from root), not
    /// insertion order, so teaching the SQL side transcript order needs a new column and a
    /// backfill -- more risk than the divergence. Both directions are pinned here instead,
    /// so a change to either detector has to confront what it does to the other.
    #[test]
    fn test_observer_detectors_diverge_marker_first_in_transcript_only() {
        // Marker sits on the transcript-first user message, which has the LATER timestamp.
        let lines = [
            user_line("a1", "null", "2025-01-15T10:05:00Z", MARKER_CONTENT),
            user_line("a2", "\"a1\"", "2025-01-15T10:00:00Z", "plain question"),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();

        let (transcript_order, timestamp_order) = both_observer_detectors(&refs);

        // Scan time skips it; prune time leaves it alone. Failing to delete is the
        // harmless direction -- the row simply stays indexed.
        assert!(
            transcript_order,
            "scan-time check should treat this as observer"
        );
        assert!(
            !timestamp_order,
            "prune SQL keys off the earliest timestamp, so it does not match here"
        );
    }

    /// The *unsafe* direction: prune would delete a session that scan-time indexing
    /// considered ordinary.
    ///
    /// Reaching it needs a non-observer session whose earliest-by-timestamp user message
    /// contains the marker literally, on a transcript where that message is not first in
    /// the file. A conversation *about* claude-mem's observer format can contain the
    /// string, so this is not purely theoretical -- see the tech-debt note. Pinned rather
    /// than fixed: changing what `prune-observer` deletes is not something to slip into a
    /// release unreviewed.
    #[test]
    fn test_observer_detectors_diverge_marker_earliest_by_timestamp_only() {
        let lines = [
            user_line("a1", "null", "2025-01-15T10:05:00Z", "plain question"),
            user_line("a2", "\"a1\"", "2025-01-15T10:00:00Z", MARKER_CONTENT),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();

        let (transcript_order, timestamp_order) = both_observer_detectors(&refs);

        assert!(
            !transcript_order,
            "scan-time check reads the transcript-first message, which is plain"
        );
        assert!(
            timestamp_order,
            "prune SQL reads the earliest timestamp, which carries the marker -- \
             this is the direction that deletes a session indexing chose to keep"
        );
    }

    /// Sanity anchor: on an ordinary timestamp-sorted transcript the two agree, which is
    /// what makes the divergence above specifically about ordering.
    #[test]
    fn test_observer_detectors_agree_on_sorted_transcript() {
        let lines = [
            user_line("a1", "null", "2025-01-15T10:00:00Z", MARKER_CONTENT),
            user_line("a2", "\"a1\"", "2025-01-15T10:05:00Z", "plain question"),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();

        let (transcript_order, timestamp_order) = both_observer_detectors(&refs);
        assert_eq!(transcript_order, timestamp_order);
        assert!(transcript_order);
    }

    // ---- prune_observer_sessions tests ----

    /// Counts index entries whose content row is gone. Reading `message_content_fts`
    /// columns directly cannot see these -- it resolves through the content table and
    /// errors on the missing row.
    fn orphan_fts_rows(conn: &Connection, needle: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM (SELECT rowid FROM message_content_fts WHERE message_content_fts MATCH ?) f
             LEFT JOIN messages m ON m.rowid = f.rowid WHERE m.rowid IS NULL",
            [needle],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn seed_observer_and_normal_rows(indexer: &ConversationIndexer) {
        let conn = indexer.connection();
        for (session, content) in [
            (
                "obs1",
                "<observed_from_primary_session>Read</observed_from_primary_session>",
            ),
            ("normal1", "how do I fix the deploy"),
        ] {
            conn.execute(
                "INSERT INTO conversations (session_id, project_path, message_count, first_message_at, last_message_at, source) VALUES (?, '/proj', 1, '2025-01-15T09:00:00', '2025-01-15T10:00:00', 'claude_code')",
                rusqlite::params![session],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (message_uuid, session_id, depth, timestamp, message_type, project_path, full_content) VALUES (?, ?, 0, '2025-01-15T10:00:00', 'user', '/proj', ?)",
                rusqlite::params![format!("msg-{}", session), session, content],
            )
            .unwrap();
        }
    }

    #[test]
    fn test_survey_observer_sessions_counts_and_samples() {
        let (_dir, indexer) = create_test_indexer();
        seed_observer_and_normal_rows(&indexer);

        let (count, sample) = indexer.survey_observer_sessions(20).unwrap();
        assert_eq!(count, 1);
        assert_eq!(sample.len(), 1);
        assert_eq!(sample[0].session_id, "obs1");
        // Field-by-field, so a reordered SELECT shows up here rather than as a mislabeled
        // confirmation prompt.
        assert_eq!(sample[0].project_path, "/proj");
        assert_eq!(sample[0].first_message_at, "2025-01-15T09:00:00");
    }

    /// The temp table is connection-scoped, so a survey that failed to clean up would make
    /// the next call on the same connection fail with "table already exists".
    #[test]
    fn test_survey_observer_sessions_is_repeatable() {
        let (_dir, indexer) = create_test_indexer();
        seed_observer_and_normal_rows(&indexer);

        let (first_count, first_sample) = indexer.survey_observer_sessions(20).unwrap();
        let (second_count, second_sample) = indexer.survey_observer_sessions(20).unwrap();
        assert_eq!(first_count, second_count);
        assert_eq!(
            first_sample
                .iter()
                .map(|s| &s.session_id)
                .collect::<Vec<_>>(),
            second_sample
                .iter()
                .map(|s| &s.session_id)
                .collect::<Vec<_>>()
        );
    }

    /// The `DROP TABLE IF EXISTS` guards exist for error paths that return before the
    /// trailing drop, leaving the connection-scoped temp table behind. Without a
    /// pre-existing table to collide with, those guards are never exercised.
    #[test]
    fn test_observer_temp_table_guards_survive_a_leaked_table() {
        let (_dir, mut indexer) = create_test_indexer();
        seed_observer_and_normal_rows(&indexer);

        indexer
            .connection()
            .execute_batch("CREATE TEMP TABLE observer_sessions(session_id TEXT);")
            .unwrap();

        let (count, _sample) = indexer.survey_observer_sessions(20).unwrap();
        assert_eq!(count, 1, "survey must not trip over a leaked temp table");

        indexer
            .connection()
            .execute_batch("CREATE TEMP TABLE observer_sessions(session_id TEXT);")
            .unwrap();

        assert_eq!(
            indexer.prune_observer_sessions().unwrap(),
            1,
            "prune must not trip over a leaked temp table"
        );
    }

    /// A survey must not consume the sessions it reports on; --dry-run runs before the
    /// real thing and the count has to still be true afterwards.
    #[test]
    fn test_survey_observer_sessions_does_not_delete() {
        let (_dir, mut indexer) = create_test_indexer();
        seed_observer_and_normal_rows(&indexer);

        indexer.survey_observer_sessions(20).unwrap();
        assert_eq!(indexer.count_observer_sessions().unwrap(), 1);
        assert_eq!(indexer.prune_observer_sessions().unwrap(), 1);
    }

    #[test]
    fn test_prune_observer_removes_both_tables() {
        let (_dir, mut indexer) = create_test_indexer();
        seed_observer_and_normal_rows(&indexer);

        assert_eq!(indexer.count_observer_sessions().unwrap(), 1);
        assert_eq!(indexer.prune_observer_sessions().unwrap(), 1);

        let conn = indexer.connection();
        let remaining_conv: Vec<String> = conn
            .prepare("SELECT session_id FROM conversations ORDER BY session_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(remaining_conv, vec!["normal1".to_string()]);

        let remaining_msgs: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining_msgs, 1);

        // The observer terms must be gone from the FTS index, not merely from `messages`.
        let orphans: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (SELECT rowid FROM message_content_fts WHERE message_content_fts MATCH 'obs') f
                 LEFT JOIN messages m ON m.rowid = f.rowid WHERE m.rowid IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0);
    }

    /// A conversation with no messages is a supported state that the raw-transcript
    /// fallback relies on, so pruning must not treat it as garbage.
    #[test]
    fn test_prune_observer_preserves_message_less_conversation() {
        let (_dir, mut indexer) = create_test_indexer();
        seed_observer_and_normal_rows(&indexer);
        indexer
            .connection()
            .execute(
                "INSERT INTO conversations (session_id, project_path, message_count, first_message_at, last_message_at, source) VALUES ('empty1', '/proj', 0, '2025-01-15T09:00:00', '2025-01-15T10:00:00', 'claude_code')",
                [],
            )
            .unwrap();

        indexer.prune_observer_sessions().unwrap();

        let survived: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM conversations WHERE session_id = 'empty1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(survived, 1);
    }

    /// The marker has to be in the *first* user message. A session that quotes it later --
    /// such as one discussing this very feature -- is a normal conversation, and deleting
    /// it is irreversible.
    #[test]
    fn test_prune_observer_ignores_marker_after_first_message() {
        let (_dir, mut indexer) = create_test_indexer();
        let conn = indexer.connection();
        conn.execute(
            "INSERT INTO conversations (session_id, project_path, message_count, first_message_at, last_message_at, source) VALUES ('discuss1', '/proj', 2, '2025-01-15T09:00:00', '2025-01-15T10:00:00', 'claude_code')",
            [],
        )
        .unwrap();
        for (uuid, ts, content) in [
            ("d1", "2025-01-15T10:00:00", "why is tree empty?"),
            (
                "d2",
                "2025-01-15T10:05:00",
                "here is a sample: <observed_from_primary_session>Read</observed_from_primary_session>",
            ),
        ] {
            conn.execute(
                "INSERT INTO messages (message_uuid, session_id, depth, timestamp, message_type, project_path, full_content) VALUES (?, 'discuss1', 0, ?, 'user', '/proj', ?)",
                rusqlite::params![uuid, ts, content],
            )
            .unwrap();
        }

        assert_eq!(indexer.count_observer_sessions().unwrap(), 0);
        assert_eq!(indexer.prune_observer_sessions().unwrap(), 0);

        let survived: i64 = indexer
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM conversations WHERE session_id = 'discuss1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(survived, 1);
    }

    /// Pruning also has to clear index entries stranded by the pre-0.15.0 trigger. Those
    /// survive the delete itself, so only the rebuild removes them.
    #[test]
    fn test_prune_observer_clears_previously_stranded_fts_rows() {
        let (_dir, mut indexer) = create_test_indexer();
        seed_observer_and_normal_rows(&indexer);

        {
            let conn = indexer.connection();
            // Reinstate the broken trigger and strand an entry through it.
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS messages_ad;
                 CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
                     DELETE FROM message_content_fts WHERE rowid = old.rowid;
                 END;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (message_uuid, session_id, depth, timestamp, message_type, project_path, full_content) VALUES ('stranded', 'normal1', 0, '2025-01-15T10:01:00', 'user', '/proj', 'zebra crossing')",
                [],
            )
            .unwrap();
            conn.execute("DELETE FROM messages WHERE message_uuid = 'stranded'", [])
                .unwrap();
            assert_eq!(
                orphan_fts_rows(conn, "zeb"),
                1,
                "fixture must actually strand an entry"
            );
        }

        indexer.prune_observer_sessions().unwrap();

        assert_eq!(orphan_fts_rows(indexer.connection(), "zeb"), 0);
    }

    /// The rebuild must be reachable on a database that never held observer sessions --
    /// stranded entries are a consequence of the old trigger, not of claude-mem.
    #[test]
    fn test_rebuild_fts_clears_stranded_rows_without_observers() {
        let (_dir, mut indexer) = create_test_indexer();

        {
            let conn = indexer.connection();
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS messages_ad;
                 CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
                     DELETE FROM message_content_fts WHERE rowid = old.rowid;
                 END;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (message_uuid, session_id, depth, timestamp, message_type, project_path, full_content) VALUES ('m1', 'sess1', 0, '2025-01-15T10:00:00', 'user', '/proj', 'zebra crossing')",
                [],
            )
            .unwrap();
            conn.execute("DELETE FROM messages WHERE message_uuid = 'm1'", [])
                .unwrap();
            assert_eq!(orphan_fts_rows(conn, "zeb"), 1);
        }

        assert_eq!(indexer.count_observer_sessions().unwrap(), 0);
        indexer.rebuild_fts().unwrap();

        assert_eq!(orphan_fts_rows(indexer.connection(), "zeb"), 0);
    }

    #[test]
    fn test_prune_observer_is_noop_on_clean_index() {
        let (_dir, mut indexer) = create_test_indexer();

        assert_eq!(indexer.count_observer_sessions().unwrap(), 0);
        assert_eq!(indexer.prune_observer_sessions().unwrap(), 0);
    }

    #[test]
    fn test_force_reindexes_unchanged_file() {
        let (dir, mut indexer) = create_test_indexer();
        let file = write_jsonl_in_dir(
            dir.path(),
            "session1",
            &[
                r#"{"uuid":"f1","parentUuid":null,"isSidechain":false,"timestamp":"2025-01-15T10:00:00Z","type":"user","sessionId":"sessF","message":{"role":"user","content":"hello there"}}"#,
            ],
        );
        indexer.index_conversation(&file).unwrap();

        // Wipe the rows but keep sync_state: without --force the mtime check short
        // circuits and nothing is restored.
        indexer
            .connection()
            .execute("DELETE FROM messages", [])
            .unwrap();
        indexer.index_conversation(&file).unwrap();
        assert_eq!(count_messages(&indexer), 0);

        indexer.set_force(true);
        indexer.index_conversation(&file).unwrap();
        assert_eq!(count_messages(&indexer), 1);
    }
}

#[cfg(test)]
mod task_notification_tests {
    use super::ConversationIndexer;
    use std::io::Write;

    const NOTIFY_JSONL: &[&str] = &[
        r#"{"uuid":"n1","parentUuid":null,"isSidechain":false,"timestamp":"2026-01-15T10:00:00Z","type":"user","sessionId":"tn1","cwd":"/tmp/p","promptSource":"system","origin":{"kind":"task-notification"},"message":{"role":"user","content":"<task-notification>\n<task-id>a514c921992797f51</task-id>\n<tool-use-id>toolu_01HAdF76aiLv559jhXdH43Xj</tool-use-id>\n<summary>Agent finished</summary>\n<result>the review found nothing</result>\n</task-notification>"}}"#,
        r#"{"uuid":"n2","parentUuid":"n1","isSidechain":false,"timestamp":"2026-01-15T10:01:00Z","type":"user","cwd":"/tmp/p","sessionId":"tn1","promptSource":"typed","origin":{"kind":"human"},"message":{"role":"user","content":"good, ship it"}}"#,
    ];

    fn parse(lines: &[&str]) -> (Option<super::ConversationMeta>, Vec<super::Message>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tn1.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        for line in lines {
            writeln!(f, "{}", line).unwrap();
        }
        f.flush().unwrap();
        let (meta, messages, _) = ConversationIndexer::parse_conversation_file_raw(&path).unwrap();
        (meta, messages)
    }

    #[test]
    fn tags_agent_notifications_and_leaves_typed_messages_alone() {
        let (_, messages) = parse(NOTIFY_JSONL);
        assert_eq!(messages.len(), 2);
        assert!(
            messages[0].content.starts_with("[Task notification] "),
            "got: {}",
            messages[0].content
        );
        // The body survives the tagging -- the point is to label it, not to suppress it.
        assert!(messages[0].content.contains("the review found nothing"));
        assert_eq!(messages[1].content, "good, ship it");
    }

    /// Consequence of the exclusion above, made explicit: a session whose every user entry
    /// is a notification has no summary at all. `[no summary]` in `list` is a worse title
    /// than a real one but a better one than `<task-notification><task-id>...`.
    #[test]
    fn a_notification_only_session_falls_back_to_no_summary() {
        let (meta, messages) = parse(&NOTIFY_JSONL[..1]);
        assert_eq!(messages.len(), 1);
        assert!(meta.and_then(|m| m.first_user_message).is_none());
    }

    #[test]
    fn a_leading_notification_does_not_become_the_conversation_summary() {
        // Otherwise `list` and `search` would show `<task-notification>` envelope XML as
        // the title of every session that opened with an agent completing.
        let (meta, _) = parse(NOTIFY_JSONL);
        let summary = meta
            .and_then(|m| m.first_user_message)
            .expect("a summary fallback should still be captured");
        assert_eq!(summary, "good, ship it");
        assert!(!summary.contains("task-notification"));
    }
}

#[cfg(test)]
mod find_session_transcript_tests {
    use super::{find_session_transcript, TranscriptLookup};
    use std::path::PathBuf;

    fn found(files: &[PathBuf], id: &str) -> Option<PathBuf> {
        match find_session_transcript(files, id) {
            TranscriptLookup::Found(path) => Some(path),
            _ => None,
        }
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|n| PathBuf::from(format!("/projects/some-project/{}.jsonl", n)))
            .collect()
    }

    #[test]
    fn resolves_an_exact_session_id() {
        let files = paths(&[
            "deadbeef-1111-2222-3333-444444444444",
            "cafebabe-1111-2222-3333-444444444444",
        ]);
        let found = found(&files, "deadbeef-1111-2222-3333-444444444444");
        assert_eq!(
            found,
            Some(PathBuf::from(
                "/projects/some-project/deadbeef-1111-2222-3333-444444444444.jsonl"
            ))
        );
    }

    #[test]
    fn resolves_a_unique_prefix() {
        let files = paths(&[
            "deadbeef-1111-2222-3333-444444444444",
            "cafebabe-1111-2222-3333-444444444444",
        ]);
        let found = found(&files, "deadbeef");
        assert_eq!(
            found,
            Some(PathBuf::from(
                "/projects/some-project/deadbeef-1111-2222-3333-444444444444.jsonl"
            ))
        );
    }

    #[test]
    fn refuses_an_ambiguous_prefix() {
        // Indexing a guess is worse than reporting nothing: the caller would then show the
        // user a tree belonging to a session they did not ask for.
        let files = paths(&[
            "deadbeef-1111-2222-3333-444444444444",
            "deadbeef-5555-6666-7777-888888888888",
        ]);
        assert!(matches!(
            find_session_transcript(&files, "deadbeef"),
            TranscriptLookup::Ambiguous(2)
        ));
    }

    #[test]
    fn returns_none_when_nothing_matches() {
        let files = paths(&["deadbeef-1111-2222-3333-444444444444"]);
        assert!(matches!(
            find_session_transcript(&files, "0badcafe"),
            TranscriptLookup::NotFound
        ));
    }

    #[test]
    fn prefers_an_exact_match_over_a_longer_sibling() {
        // A full id that is also a prefix of another file must not read as ambiguous.
        let files = paths(&[
            "deadbeef-1111-2222-3333-444444444444",
            "deadbeef-1111-2222-3333-444444444444-resumed",
        ]);
        let found = found(&files, "deadbeef-1111-2222-3333-444444444444");
        assert_eq!(
            found,
            Some(PathBuf::from(
                "/projects/some-project/deadbeef-1111-2222-3333-444444444444.jsonl"
            ))
        );
    }
}
