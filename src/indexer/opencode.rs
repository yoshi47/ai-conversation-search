use std::collections::HashMap;
use std::path::PathBuf;

use rusqlite::Connection;

use crate::db;
use crate::error::Result;

const DEFAULT_OPENCODE_DB: &str = "~/.local/share/opencode/opencode.db";
const OC_PREFIX: &str = "oc:";

/// Version of the OpenCode extraction logic, stored in `conversations.extractor_version`.
/// It starts at 2 because NULL already stands for 1: rows from binaries that predate the
/// column and read only `content[]`. Bump it when extraction changes, so rows built by the
/// previous logic are re-indexed. Rows an older binary writes come back as NULL (its INSERT
/// does not name the column) and are re-indexed the same way.
const OPENCODE_EXTRACTOR_VERSION: i64 = 2;

/// Fewest assistant messages in one run before `unreadable_warning` judges them, so one short
/// session (an aborted reply, a few tool-only steps) cannot raise it.
const UNREADABLE_CHECK_MIN_ROWS: usize = 20;

/// Fewest user messages in one run before a run without any assistant message is suspicious.
const UNREADABLE_CHECK_MIN_USER_ROWS: usize = 3;

/// Rows one session or run read, counted to notice when OpenCode stores messages somewhere new.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ReadStats {
    pub(crate) user_rows: usize,
    pub(crate) assistant_rows: usize,
    /// Assistant rows that produced no searchable content at all.
    pub(crate) empty_assistant_rows: usize,
    /// Assistant rows with reply text, not only tool calls or reasoning.
    pub(crate) text_assistant_rows: usize,
}

impl ReadStats {
    fn of(messages: &[MessageRow]) -> Self {
        let mut read = Self::default();
        for (_, role, _, content, _, has_text) in messages {
            match role.as_str() {
                "user" => read.user_rows += 1,
                "assistant" => {
                    read.assistant_rows += 1;
                    if content.trim().is_empty() {
                        read.empty_assistant_rows += 1;
                    }
                    if *has_text {
                        read.text_assistant_rows += 1;
                    }
                }
                _ => {}
            }
        }
        read
    }

    fn add(&mut self, other: ReadStats) {
        self.user_rows += other.user_rows;
        self.assistant_rows += other.assistant_rows;
        self.empty_assistant_rows += other.empty_assistant_rows;
        self.text_assistant_rows += other.text_assistant_rows;
    }
}

/// What indexing one session wrote and read.
#[derive(Debug, Default)]
struct SessionIndexed {
    messages: usize,
    read: ReadStats,
}

/// What one indexing run did: sessions written, and the rows read across them.
#[derive(Debug, Default)]
struct IndexRun {
    indexed: usize,
    read: ReadStats,
}

struct SessionInfo<'a> {
    session_id_raw: &'a str,
    title: Option<&'a str>,
    directory: Option<&'a str>,
    time_created: i64,
    time_updated: i64,
    worktree: Option<&'a str>,
}

pub fn get_opencode_db_path() -> String {
    if let Ok(home) = std::env::var("OPENCODE_HOME") {
        format!("{}/opencode.db", home)
    } else {
        DEFAULT_OPENCODE_DB.to_string()
    }
}

pub struct OpenCodeIndexer {
    search_db_path: String,
    opencode_db_path: PathBuf,
    quiet: bool,
}

impl OpenCodeIndexer {
    pub fn new(search_db_path: Option<&str>, opencode_db_path: Option<&str>, quiet: bool) -> Self {
        let oc_path = opencode_db_path
            .map(|s| s.to_string())
            .unwrap_or_else(get_opencode_db_path);

        Self {
            search_db_path: search_db_path.unwrap_or(db::DEFAULT_DB_PATH).to_string(),
            opencode_db_path: db::expand_path(&oc_path),
            quiet,
        }
    }

    fn log(&self, msg: &str) {
        if !self.quiet {
            eprintln!("{}", msg);
        }
    }

    fn connect_opencode(&self) -> Result<Option<Connection>> {
        if !self.opencode_db_path.exists() {
            self.log(&format!(
                "OpenCode DB not found: {}",
                self.opencode_db_path.display()
            ));
            return Ok(None);
        }

        // Not a `file:...?mode=ro` URI: the path is not percent-encoded, so `?`, `#`
        // or `%` in it would open a different file.
        let conn = Connection::open_with_flags(
            &self.opencode_db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Ok(Some(conn))
    }

    fn epoch_ms_to_iso(epoch_ms: i64) -> String {
        use chrono::{DateTime, Utc};
        let dt = DateTime::from_timestamp_millis(epoch_ms).unwrap_or(DateTime::<Utc>::MIN_UTC);
        dt.format("%Y-%m-%dT%H:%M:%S.%3fZ").to_string()
    }

    fn build_message_content(parts: &[serde_json::Value]) -> String {
        let mut text_parts = Vec::new();
        for data in parts {
            match data.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(text) = data.get("text").and_then(|t| t.as_str()) {
                        if !text.is_empty() {
                            text_parts.push(text.to_string());
                        }
                    }
                }
                Some("tool") => {
                    let tool_name = data
                        .get("name")
                        .and_then(|t| t.as_str())
                        .unwrap_or("unknown");
                    text_parts.push(format!("[Tool: {}]", tool_name));
                    if let Some(state) = data.get("state").and_then(|s| s.as_object()) {
                        if let Some(input) = state.get("input").and_then(|i| i.as_object()) {
                            if let Some(cmd) = input.get("command").and_then(|c| c.as_str()) {
                                if !cmd.is_empty() {
                                    text_parts.push(cmd.to_string());
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        text_parts.join("\n")
    }

    pub fn scan_and_index(&self, days_back: Option<i64>) -> Result<usize> {
        let oc_conn = match self.connect_opencode()? {
            Some(c) => c,
            None => return Ok(0),
        };

        let search_conn = db::connect(&self.search_db_path, false)?;

        // Ensure sync table
        search_conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS opencode_sync_state (
                key TEXT PRIMARY KEY,
                value TEXT
            )",
        )?;

        let run = self.do_index(&oc_conn, &search_conn, days_back)?;
        if let Some(warning) = unreadable_warning(&run.read) {
            // Even under --quiet: a storage change upstream otherwise drops replies without a
            // trace. Background runs only reach the log, which `status` scans for "failed".
            eprintln!("  {}", warning);
        }
        Ok(run.indexed)
    }

    fn get_last_sync_time(conn: &Connection) -> Option<i64> {
        conn.query_row(
            "SELECT value FROM opencode_sync_state WHERE key = 'last_sync_time'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|v| v.parse().ok())
    }

    fn set_last_sync_time(conn: &Connection, time_ms: i64) {
        let _ = conn.execute(
            "INSERT OR REPLACE INTO opencode_sync_state (key, value) VALUES ('last_sync_time', ?)",
            [time_ms.to_string()],
        );
    }

    fn do_index(
        &self,
        oc_conn: &Connection,
        search_conn: &Connection,
        days_back: Option<i64>,
    ) -> Result<IndexRun> {
        let last_sync = Self::get_last_sync_time(search_conn);

        let cutoff_ms: i64 = if let Some(d) = days_back {
            let cutoff = chrono::Local::now() - chrono::TimeDelta::days(d);
            cutoff.timestamp_millis()
        } else {
            last_sync.unwrap_or_default()
        };

        let (sessions, skipped) = fetch_sessions(oc_conn, cutoff_ms)?;
        if skipped > 0 {
            // Even under --quiet: an upstream schema change would otherwise just index nothing.
            eprintln!("  Skipped {} unreadable OpenCode session row(s)", skipped);
        }

        if sessions.is_empty() {
            self.log("No new OpenCode sessions to index");
            return Ok(IndexRun::default());
        }

        self.log(&format!(
            "Found {} OpenCode sessions to index",
            sessions.len()
        ));

        let mut max_time_updated = cutoff_ms;
        let mut min_failed_time_updated: Option<i64> = None;
        let mut indexed_count: usize = 0;
        let mut read = ReadStats::default();

        for (id, title, directory, time_created, time_updated, worktree) in &sessions {
            let info = SessionInfo {
                session_id_raw: id,
                title: title.as_deref(),
                directory: directory.as_deref(),
                time_created: *time_created,
                time_updated: *time_updated,
                worktree: worktree.as_deref(),
            };
            // index_session deletes the old rows before inserting, so each session gets
            // its own transaction: a failure must roll back the delete, not commit it.
            let tx = search_conn.unchecked_transaction()?;
            let outcome = match self.index_session(oc_conn, &tx, &info) {
                Ok(indexed) => tx.commit().map(|()| indexed).map_err(Into::into),
                Err(e) => Err(e),
            };
            match outcome {
                Ok(indexed) => {
                    if indexed.messages > 0 {
                        indexed_count += 1;
                    }
                    read.add(indexed.read);
                    max_time_updated = max_time_updated.max(*time_updated);
                }
                Err(e) => {
                    // Even under --quiet: the background indexer's stderr is its only record.
                    eprintln!("  Error indexing session {}: {}", id, e);
                    min_failed_time_updated = Some(
                        min_failed_time_updated.map_or(*time_updated, |t| t.min(*time_updated)),
                    );
                }
            }
        }

        // Stop short of the oldest failed session so the next cursor-based run retries it.
        let cursor = match min_failed_time_updated {
            Some(failed) => max_time_updated.min(failed - 1),
            None => max_time_updated,
        };
        if cursor > cutoff_ms {
            Self::set_last_sync_time(search_conn, cursor);
        }

        self.log(&format!("Indexed {} OpenCode sessions", indexed_count));
        Ok(IndexRun {
            indexed: indexed_count,
            read,
        })
    }

    fn index_session(
        &self,
        oc_conn: &Connection,
        search_conn: &Connection,
        info: &SessionInfo<'_>,
    ) -> Result<SessionIndexed> {
        let session_id = format!("{}{}", OC_PREFIX, info.session_id_raw);
        let work_dir = info.worktree.or(info.directory).unwrap_or("");

        let session_updated_iso = Self::epoch_ms_to_iso(info.time_updated);

        // Check if already up to date
        if let Ok(existing_last) = search_conn.query_row(
            "SELECT last_message_at FROM conversations WHERE session_id = ?",
            [&session_id],
            |row| row.get::<_, String>(0),
        ) {
            if existing_last == session_updated_iso {
                // Up to date, but rows indexed before model tracking have NULL models, and
                // rows built by an older extractor (or written by an older binary, whose
                // INSERT leaves extractor_version NULL) miss content this one reads.
                // Re-index those instead of skipping, so one pass backfills them without a
                // full database rebuild.
                let (stored_model, stored_version): (Option<String>, Option<i64>) = search_conn
                    .query_row(
                        "SELECT model, extractor_version FROM conversations WHERE session_id = ?",
                        [&session_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap_or((None, None));
                if stored_model
                    .as_deref()
                    .is_some_and(|m| !m.trim().is_empty())
                    && stored_version.is_some_and(|v| v >= OPENCODE_EXTRACTOR_VERSION)
                {
                    return Ok(SessionIndexed::default());
                }
            }
            // Delete existing for re-index
            search_conn.execute("DELETE FROM messages WHERE session_id = ?", [&session_id])?;
        }

        let (messages, skipped) = fetch_messages(oc_conn, info.session_id_raw)?;
        if skipped > 0 {
            // Even under --quiet: an upstream schema change would otherwise just index nothing.
            eprintln!(
                "  Skipped {} unreadable message or part row(s) in OpenCode session {}",
                skipped, info.session_id_raw
            );
        }

        let session_model = super::distinct_model_list(
            &messages
                .iter()
                .map(|(_, _, _, _, model, _)| model.clone())
                .collect::<Vec<_>>(),
        );
        let read = ReadStats::of(&messages);

        let mut msg_count: usize = 0;
        let mut first_timestamp: Option<String> = None;
        let mut root_message_uuid: Option<String> = None;
        let mut leaf_message_uuid: Option<String> = None;

        for (msg_id, role, msg_time_created, content, model, _) in &messages {
            if content.trim().is_empty() {
                continue;
            }

            let timestamp = Self::epoch_ms_to_iso(*msg_time_created);
            let message_uuid = format!("{}{}", OC_PREFIX, msg_id);

            if first_timestamp.is_none() {
                first_timestamp = Some(timestamp.clone());
            }
            if root_message_uuid.is_none() {
                root_message_uuid = Some(message_uuid.clone());
            }
            leaf_message_uuid = Some(message_uuid.clone());
            search_conn.execute(
                "INSERT OR REPLACE INTO messages (message_uuid, session_id, parent_uuid, is_sidechain, depth, timestamp, message_type, project_path, conversation_file, full_content, is_meta_conversation, is_tool_noise, model) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![
                    message_uuid,
                    session_id,
                    Option::<String>::None,
                    false,
                    msg_count as i64,
                    timestamp,
                    role,
                    work_dir,
                    self.opencode_db_path.to_string_lossy(),
                    content,
                    false,
                    false,
                    model,
                ],
            )?;
            msg_count += 1;
        }

        if msg_count == 0 {
            // A re-index that leaves nothing searchable must not keep a conversations row
            // pointing at the messages deleted above.
            search_conn.execute(
                "DELETE FROM conversations WHERE session_id = ?",
                [&session_id],
            )?;
            return Ok(SessionIndexed { messages: 0, read });
        }

        let repo_root = if !work_dir.is_empty() {
            super::resolve_repo_root_cached(search_conn, work_dir)
        } else {
            None
        };

        // Blank-rejecting, not just None-rejecting: a whitespace-only upstream title would
        // otherwise be stored and render as an empty row in `list`.
        let display_title = info
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("Untitled");
        let session_created_iso = Self::epoch_ms_to_iso(info.time_created);

        search_conn.execute(
            "INSERT OR REPLACE INTO conversations (session_id, project_path, repo_root, conversation_file, root_message_uuid, leaf_message_uuid, conversation_summary, first_message_at, last_message_at, message_count, source, model, extractor_version) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'opencode', ?, ?)",
            rusqlite::params![
                session_id,
                work_dir,
                repo_root,
                self.opencode_db_path.to_string_lossy(),
                root_message_uuid,
                leaf_message_uuid,
                display_title,
                first_timestamp.as_deref().unwrap_or(&session_created_iso),
                session_updated_iso,
                msg_count as i64,
                session_model,
                OPENCODE_EXTRACTOR_VERSION,
            ],
        )?;

        self.log(&format!(
            "  Indexed session: {} ({} messages)",
            display_title, msg_count
        ));
        Ok(SessionIndexed {
            messages: msg_count,
            read,
        })
    }
}

/// A warning when a run read so little of the replies that OpenCode has likely moved them
/// again, or None. Each rule needs enough rows that ordinary sessions (aborted replies,
/// tool-only steps) never trip it. Worded with "failed" so `status` reports it.
pub(crate) fn unreadable_warning(read: &ReadStats) -> Option<String> {
    let enough_replies = read.assistant_rows >= UNREADABLE_CHECK_MIN_ROWS;
    let suspicious = (enough_replies && read.empty_assistant_rows * 2 > read.assistant_rows)
        || (enough_replies && read.text_assistant_rows == 0)
        || (read.user_rows >= UNREADABLE_CHECK_MIN_USER_ROWS && read.assistant_rows == 0);
    suspicious.then(|| {
        format!(
            "Warning: failed to read most OpenCode replies ({} of {} assistant messages empty, \
             {} with text, {} user messages); the OpenCode storage format may have changed",
            read.empty_assistant_rows,
            read.assistant_rows,
            read.text_assistant_rows,
            read.user_rows
        )
    })
}

/// Whether any part carries reply text, as opposed to only tool calls or reasoning.
fn has_text_part(parts: &[serde_json::Value]) -> bool {
    parts.iter().any(|part| {
        part.get("type").and_then(|t| t.as_str()) == Some("text")
            && part
                .get("text")
                .and_then(|t| t.as_str())
                .is_some_and(|t| !t.trim().is_empty())
    })
}

/// Whether this OpenCode DB stores message parts in their own table.
fn has_session_part(conn: &Connection) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'session_part'",
        [],
        |row| row.get(0),
    )?;
    Ok(n > 0)
}

/// (id, title, directory, time_created, time_updated, worktree)
type SessionRow = (
    String,
    Option<String>,
    Option<String>,
    i64,
    i64,
    Option<String>,
);

/// Sessions updated after `cutoff_ms`, plus the number of rows that could not be read.
fn fetch_sessions(conn: &Connection, cutoff_ms: i64) -> Result<(Vec<SessionRow>, usize)> {
    // session_v2.time_updated is not bumped on every appended message, so using it
    // alone as the sync cursor would miss sessions that grew after the last run.
    // A part can also change after its message row while a reply streams in; without
    // its time, index_session would judge the session up to date and keep the cut-off
    // reply until the finished reply updates the message row.
    // Each term is COALESCEd: SQLite's multi-argument MAX is NULL if any argument is, which
    // would drop every session without parts from the WHERE below.
    let part_time = if has_session_part(conn)? {
        ", COALESCE((SELECT MAX(sp.time_updated) FROM session_part sp WHERE sp.session_id = s.id), 0)"
    } else {
        ""
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT id, title, directory, time_created, time_updated, worktree FROM (
             SELECT s.id, s.title, s.directory, s.time_created,
                    MAX(s.time_updated, COALESCE(
                        (SELECT MAX(m.time_updated) FROM session_message m WHERE m.session_id = s.id),
                        0){part_time}) AS time_updated,
                    p.worktree
             FROM session_v2 s
             JOIN project p ON s.project_id = p.id)
         WHERE time_updated > ?
         ORDER BY time_updated DESC"
    ))?;
    let mut rows = Vec::new();
    let mut skipped = 0;
    for row in stmt.query_map([cutoff_ms], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
        ))
    })? {
        match row {
            Ok(row) => rows.push(row),
            Err(_) => skipped += 1,
        }
    }
    Ok((rows, skipped))
}

/// (message id, role, time_created, content, model, has_text) for user/assistant messages, in
/// order. `has_text` is whether the row carried readable text, not only tool calls.
type MessageRow = (String, String, i64, String, Option<String>, bool);

/// Extract `provider/id` from an OpenCode assistant message envelope.
///
/// Returns None for user messages (no `model` key) and for empty ids, so
/// "unknown" stays NULL rather than an empty string in the index.
fn extract_model(data: &serde_json::Value, role: &str) -> Option<String> {
    if role != "assistant" {
        return None;
    }
    let model = data.get("model")?;
    let id = model
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let provider = model
        .get("providerID")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match provider {
        Some(p) => Some(format!("{}/{}", p, id)),
        None => Some(id.to_string()),
    }
}

/// Assistant parts that newer OpenCode stores outside the message envelope, keyed by message
/// id in `ordinal` order, plus the number of rows that could not be read. Empty when the DB
/// predates the `session_part` table.
fn fetch_parts(
    conn: &Connection,
    session_id: &str,
) -> Result<(HashMap<String, Vec<serde_json::Value>>, usize)> {
    let mut parts: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    let mut skipped = 0;
    if !has_session_part(conn)? {
        return Ok((parts, skipped));
    }
    let mut stmt = conn.prepare(
        "SELECT message_id, data FROM session_part
         WHERE session_id = ?
         ORDER BY message_id, ordinal",
    )?;
    for row in stmt.query_map([session_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let Ok((message_id, data)) = row else {
            skipped += 1;
            continue;
        };
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&data) else {
            skipped += 1;
            continue;
        };
        parts.entry(message_id).or_default().push(data);
    }
    Ok((parts, skipped))
}

/// Messages of `session_id`, plus the number of rows or JSON envelopes that could not be read.
fn fetch_messages(conn: &Connection, session_id: &str) -> Result<(Vec<MessageRow>, usize)> {
    let (parts_by_message, mut skipped) = fetch_parts(conn, session_id)?;
    let mut stmt = conn.prepare(
        "SELECT id, type, time_created, data FROM session_message
         WHERE session_id = ? AND type IN ('user', 'assistant')
         ORDER BY seq ASC",
    )?;
    let mut rows = Vec::new();
    for row in stmt.query_map([session_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })? {
        let Ok((id, role, time_created, data)) = row else {
            skipped += 1;
            continue;
        };
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&data) else {
            skipped += 1;
            continue;
        };
        // User text is the envelope's `text`. Assistant parts are embedded in `content[]` by
        // older OpenCode and stored in `session_part` (with `content[]` left empty) by newer.
        let (content, has_text) = if role == "user" {
            let text = data
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();
            let has_text = !text.trim().is_empty();
            (text, has_text)
        } else {
            let embedded = data
                .get("content")
                .and_then(|c| c.as_array())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let parts = if embedded.is_empty() {
                parts_by_message.get(&id).map(Vec::as_slice).unwrap_or(&[])
            } else {
                embedded
            };
            (
                OpenCodeIndexer::build_message_content(parts),
                has_text_part(parts),
            )
        };
        let model = extract_model(&data, &role);
        rows.push((id, role, time_created, content, model, has_text));
    }
    Ok((rows, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(parts: &[&str]) -> Vec<serde_json::Value> {
        parts
            .iter()
            .map(|p| serde_json::from_str(p).unwrap())
            .collect()
    }

    #[test]
    fn test_epoch_ms_to_iso() {
        let result = OpenCodeIndexer::epoch_ms_to_iso(1705312800000);
        assert_eq!(result, "2024-01-15T10:00:00.000Z");
    }

    #[test]
    fn test_epoch_ms_to_iso_zero() {
        let result = OpenCodeIndexer::epoch_ms_to_iso(0);
        assert_eq!(result, "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn test_build_message_content_text() {
        let parts = parse(&[r#"{"type":"text","text":"Hello world"}"#]);
        let result = OpenCodeIndexer::build_message_content(&parts);
        assert_eq!(result, "Hello world");
    }

    #[test]
    fn test_build_message_content_tool() {
        let parts = parse(&[r#"{"type":"tool","name":"bash","state":{"input":{"command":"ls"}}}"#]);
        let result = OpenCodeIndexer::build_message_content(&parts);
        assert_eq!(result, "[Tool: bash]\nls");
    }

    #[test]
    fn test_build_message_content_empty() {
        let result = OpenCodeIndexer::build_message_content(&[]);
        assert_eq!(result, "");
    }

    #[test]
    fn test_build_message_content_mixed() {
        let parts = parse(&[
            r#"{"type":"text","text":"First line"}"#,
            r#"{"type":"tool","name":"grep","state":{"input":{"command":"grep -r foo"}}}"#,
            r#"{"type":"reasoning","text":"hidden"}"#,
            r#"{"type":"text","text":"Summary"}"#,
        ]);
        let result = OpenCodeIndexer::build_message_content(&parts);
        assert_eq!(result, "First line\n[Tool: grep]\ngrep -r foo\nSummary");
    }

    fn oc_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT NOT NULL);
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT,
                directory TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
            CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                type TEXT NOT NULL, seq INTEGER NOT NULL, time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL, data TEXT NOT NULL);
            INSERT INTO project VALUES ('p1', '/repo');
            INSERT INTO session_v2 VALUES ('s1', 'p1', 'T', '/repo/sub', 100, 200);
            INSERT INTO session_message VALUES
              ('m3', 's1', 'assistant', 3, 150, 900,
               '{"content":[{"type":"reasoning","text":"hidden"},{"type":"text","text":"answer"},{"type":"tool","name":"shell","state":{"input":{"command":"ls"}}}]}'),
              ('m1', 's1', 'user', 1, 110, 110, '{"text":"question","files":[]}'),
              ('m2', 's1', 'synthetic', 2, 120, 120, '{"text":"<system-reminder>"}'),
              ('m4', 's1', 'system', 4, 160, 160, '{"text":"date changed"}');
            "#,
        )
        .unwrap();
        conn
    }

    #[test]
    fn test_fetch_messages_keeps_only_user_and_assistant_in_seq_order() {
        let (rows, skipped) = fetch_messages(&oc_db(), "s1").unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(
            rows,
            vec![
                (
                    "m1".into(),
                    "user".into(),
                    110,
                    "question".into(),
                    None,
                    true
                ),
                (
                    "m3".into(),
                    "assistant".into(),
                    150,
                    "answer\n[Tool: shell]\nls".into(),
                    None,
                    true,
                ),
            ]
        );
    }

    #[test]
    fn test_extract_model_provider_and_id() {
        let data: serde_json::Value = serde_json::from_str(
            r#"{"model":{"id":"muse-spark-1.3-contributor-free","providerID":"opencode","variant":"default"},"content":[]}"#,
        )
        .unwrap();
        assert_eq!(
            extract_model(&data, "assistant").as_deref(),
            Some("opencode/muse-spark-1.3-contributor-free")
        );
        // User messages never carry a model, even if the envelope has one.
        assert_eq!(extract_model(&data, "user"), None);
        let bare: serde_json::Value =
            serde_json::from_str(r#"{"model":{"id":"gpt-5"},"content":[]}"#).unwrap();
        assert_eq!(extract_model(&bare, "assistant").as_deref(), Some("gpt-5"));
        let empty: serde_json::Value = serde_json::from_str(r#"{"content":[]}"#).unwrap();
        assert_eq!(extract_model(&empty, "assistant"), None);
    }

    #[test]
    fn test_fetch_sessions_uses_latest_message_time_as_updated() {
        // session_v2.time_updated (200) lags the last message (900); the cursor must use 900
        // or a session that grew after the last sync would be skipped.
        let conn = oc_db();
        let (rows, skipped) = fetch_sessions(&conn, 500).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(
            rows,
            vec![(
                "s1".into(),
                Some("T".into()),
                Some("/repo/sub".into()),
                100,
                900,
                Some("/repo".into())
            )]
        );
        assert!(fetch_sessions(&conn, 900).unwrap().0.is_empty());
    }

    fn search_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(include_str!("../../data/schema.sql"))
            .unwrap();
        crate::schema::init_schema(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS opencode_sync_state (key TEXT PRIMARY KEY, value TEXT)",
        )
        .unwrap();
        conn
    }

    fn test_indexer() -> OpenCodeIndexer {
        OpenCodeIndexer {
            search_db_path: String::new(),
            opencode_db_path: PathBuf::from("/nonexistent/opencode.db"),
            quiet: true,
        }
    }

    fn contents(conn: &Connection, session_id: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT full_content FROM messages WHERE session_id = ? ORDER BY depth")
            .unwrap();
        stmt.query_map([session_id], |row| row.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn fail_inserts_for(conn: &Connection, session_id: &str) {
        conn.execute_batch(&format!(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON messages
             WHEN NEW.session_id = '{}' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            session_id
        ))
        .unwrap();
    }

    #[test]
    fn test_failed_session_keeps_old_messages_and_holds_cursor() {
        let oc = oc_db();
        oc.execute_batch(
            r#"INSERT INTO session_v2 VALUES ('s2', 'p1', 'T2', '/repo', 100, 300);
               INSERT INTO session_message VALUES ('n1', 's2', 'user', 1, 110, 300, '{"text":"old s2"}');"#,
        )
        .unwrap();
        let search = search_db();
        let indexer = test_indexer();
        assert_eq!(indexer.do_index(&oc, &search, None).unwrap().indexed, 2);

        // Both sessions grow; s2 (older) fails while s1 (newer) succeeds.
        oc.execute_batch(
            r#"INSERT INTO session_message VALUES ('n2', 's2', 'user', 2, 2000, 2000, '{"text":"new s2"}');
               INSERT INTO session_message VALUES ('m5', 's1', 'user', 5, 3000, 3000, '{"text":"new s1"}');"#,
        )
        .unwrap();
        fail_inserts_for(&search, "oc:s2");
        indexer.do_index(&oc, &search, None).unwrap();

        assert_eq!(contents(&search, "oc:s2"), vec!["old s2".to_string()]);
        assert!(contents(&search, "oc:s1").contains(&"new s1".to_string()));
        let cursor = OpenCodeIndexer::get_last_sync_time(&search).unwrap();
        assert!(
            cursor < 2000,
            "cursor {} skipped the failed session",
            cursor
        );

        search.execute_batch("DROP TRIGGER fail_insert;").unwrap();
        indexer.do_index(&oc, &search, None).unwrap();
        assert_eq!(
            contents(&search, "oc:s2"),
            vec!["old s2".to_string(), "new s2".to_string()]
        );
    }

    /// A DB damaged before the fix (messages deleted, conversations row left with the
    /// old last_message_at) is repaired by a full `index --all` pass.
    #[test]
    fn test_full_pass_repairs_session_whose_messages_were_deleted() {
        let oc = oc_db();
        // Inside the 9999-day window that `index --all` passes.
        oc.execute(
            "UPDATE session_message SET time_updated = ? WHERE id = 'm3'",
            [chrono::Utc::now().timestamp_millis()],
        )
        .unwrap();
        let search = search_db();
        let indexer = test_indexer();
        indexer.do_index(&oc, &search, None).unwrap();

        search
            .execute_batch(
                "DELETE FROM messages WHERE session_id = 'oc:s1';
                 UPDATE conversations SET last_message_at = '1970-01-01T00:00:00.500Z'
                 WHERE session_id = 'oc:s1';",
            )
            .unwrap();
        indexer.do_index(&oc, &search, Some(9999)).unwrap();
        assert_eq!(
            contents(&search, "oc:s1"),
            vec![
                "question".to_string(),
                "answer\n[Tool: shell]\nls".to_string()
            ]
        );
    }

    #[test]
    fn test_root_and_leaf_point_at_indexed_messages() {
        let oc = oc_db();
        oc.execute_batch(
            r#"INSERT INTO session_message VALUES
                 ('m0', 's1', 'user', 0, 105, 105, '{"text":"  "}'),
                 ('m9', 's1', 'assistant', 9, 170, 170, '{"content":[]}');"#,
        )
        .unwrap();
        let search = search_db();
        test_indexer().do_index(&oc, &search, None).unwrap();
        let (root, leaf): (String, String) = search
            .query_row(
                "SELECT root_message_uuid, leaf_message_uuid FROM conversations WHERE session_id = 'oc:s1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((root.as_str(), leaf.as_str()), ("oc:m1", "oc:m3"));
    }

    #[test]
    fn test_reindex_with_no_content_drops_conversation_row() {
        let oc = oc_db();
        let search = search_db();
        let indexer = test_indexer();
        indexer.do_index(&oc, &search, None).unwrap();

        oc.execute_batch(
            r#"UPDATE session_message SET data = '{"text":""}' WHERE id = 'm1';
               UPDATE session_message SET data = '{"content":[]}', time_updated = 1000 WHERE id = 'm3';"#,
        )
        .unwrap();
        indexer.do_index(&oc, &search, None).unwrap();
        let rows: i64 = search
            .query_row(
                "SELECT COUNT(*) FROM conversations WHERE session_id = 'oc:s1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn test_fetch_messages_reports_skipped_rows() {
        let oc = oc_db();
        oc.execute_batch(
            r#"INSERT INTO session_message VALUES
                 ('b1', 's1', 'user', 5, 170, 170, 'not json'),
                 ('b2', 's1', 'user', 6, 180, 180, X'00');"#,
        )
        .unwrap();
        let (rows, skipped) = fetch_messages(&oc, "s1").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(skipped, 2);
    }

    #[test]
    fn test_fetch_sessions_reports_skipped_rows() {
        let oc = oc_db();
        oc.execute_batch("INSERT INTO session_v2 VALUES ('s2', 'p1', 'T2', '/repo', 'abc', 300);")
            .unwrap();
        let (rows, skipped) = fetch_sessions(&oc, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(skipped, 1);
    }

    const PART_TABLE: &str = "CREATE TABLE session_part (message_id TEXT NOT NULL,
        session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT,
        time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL,
        PRIMARY KEY (message_id, ordinal));";

    /// `oc_db` with s1's assistant reply stored the way newer OpenCode does: an empty
    /// `content[]` in the envelope and the parts in `session_part`, inserted out of order.
    fn oc_db_with_parts() -> Connection {
        let conn = oc_db();
        conn.execute_batch(PART_TABLE).unwrap();
        conn.execute_batch(
            r#"UPDATE session_message
                 SET data = '{"model":{"id":"m","providerID":"p"},"content":[]}' WHERE id = 'm3';
               INSERT INTO session_part VALUES
                 ('m3', 's1', 2, 'tool', 'c1', 150, 900,
                  '{"type":"tool","id":"c1","name":"shell","state":{"input":{"command":"ls"}}}'),
                 ('m3', 's1', 0, 'reasoning', NULL, 150, 900, '{"type":"reasoning","text":"hidden"}'),
                 ('m3', 's1', 1, 'text', NULL, 150, 900, '{"type":"text","text":"answer"}');"#,
        )
        .unwrap();
        conn
    }

    fn contents_of(rows: &[MessageRow]) -> Vec<(&str, &str)> {
        rows.iter()
            .map(|(id, _, _, content, _, _)| (id.as_str(), content.as_str()))
            .collect()
    }

    #[test]
    fn test_fetch_messages_reads_parts_when_content_is_empty() {
        let (rows, skipped) = fetch_messages(&oc_db_with_parts(), "s1").unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(
            contents_of(&rows),
            vec![("m1", "question"), ("m3", "answer\n[Tool: shell]\nls")]
        );
        assert_eq!(rows[1].4.as_deref(), Some("p/m"));
    }

    #[test]
    fn test_fetch_messages_prefers_embedded_content() {
        let oc = oc_db_with_parts();
        oc.execute_batch(
            r#"INSERT INTO session_message VALUES
                 ('m5', 's1', 'assistant', 5, 170, 170,
                  '{"content":[{"type":"text","text":"embedded"}]}');
               INSERT INTO session_part VALUES
                 ('m5', 's1', 0, 'text', NULL, 170, 170, '{"type":"text","text":"stray"}');"#,
        )
        .unwrap();
        let (rows, _) = fetch_messages(&oc, "s1").unwrap();
        assert_eq!(contents_of(&rows).last(), Some(&("m5", "embedded")));
    }

    #[test]
    fn test_fetch_messages_counts_unreadable_parts() {
        let oc = oc_db_with_parts();
        oc.execute(
            "INSERT INTO session_part VALUES ('m3', 's1', 3, 'text', NULL, 150, 900, 'not json')",
            [],
        )
        .unwrap();
        let (rows, skipped) = fetch_messages(&oc, "s1").unwrap();
        assert_eq!(skipped, 1);
        assert_eq!(rows[1].3, "answer\n[Tool: shell]\nls");
    }

    #[test]
    fn test_fetch_sessions_uses_latest_part_time() {
        let oc = oc_db_with_parts();
        oc.execute(
            "UPDATE session_part SET time_updated = 1200 WHERE message_id = 'm3' AND ordinal = 2",
            [],
        )
        .unwrap();
        let (rows, _) = fetch_sessions(&oc, 0).unwrap();
        assert_eq!(rows[0].4, 1200);
    }

    #[test]
    fn test_fetch_sessions_keeps_sessions_without_parts() {
        let oc = oc_db_with_parts();
        oc.execute_batch(
            r#"INSERT INTO session_v2 VALUES ('s2', 'p1', 'T2', '/repo', 100, 300);
               INSERT INTO session_message VALUES
                 ('n1', 's2', 'user', 1, 110, 300, '{"text":"no parts"}');"#,
        )
        .unwrap();
        let (rows, _) = fetch_sessions(&oc, 0).unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(ids, vec!["s1", "s2"]);

        let empty_parts = oc_db();
        empty_parts.execute_batch(PART_TABLE).unwrap();
        assert_eq!(fetch_sessions(&empty_parts, 0).unwrap().0.len(), 1);
    }

    /// s1 indexed in full, inside the 9999-day window that `index --all` passes.
    fn indexed_session_with_parts() -> (Connection, Connection, OpenCodeIndexer) {
        let oc = oc_db_with_parts();
        oc.execute(
            "UPDATE session_message SET time_updated = ? WHERE id = 'm3'",
            [chrono::Utc::now().timestamp_millis()],
        )
        .unwrap();
        let search = search_db();
        let indexer = test_indexer();
        indexer.do_index(&oc, &search, Some(9999)).unwrap();
        (oc, search, indexer)
    }

    /// Leaves s1 the way other extraction logic would: the reply missing from the index,
    /// `version` in extractor_version, and time and model still saying "up to date".
    fn forget_reply(search: &Connection, version: Option<i64>) {
        search
            .execute(
                "DELETE FROM messages WHERE session_id = 'oc:s1' AND message_type = 'assistant'",
                [],
            )
            .unwrap();
        search
            .execute(
                "UPDATE conversations SET extractor_version = ? WHERE session_id = 'oc:s1'",
                [version],
            )
            .unwrap();
    }

    fn stored_extractor_version(search: &Connection) -> Option<i64> {
        search
            .query_row(
                "SELECT extractor_version FROM conversations WHERE session_id = 'oc:s1'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// A row written by an older binary (NULL) or by older extraction logic must be
    /// re-indexed, so the reply it lacks becomes searchable.
    #[test]
    fn test_full_pass_reindexes_rows_from_an_older_extractor() {
        for stored in [None, Some(OPENCODE_EXTRACTOR_VERSION - 1)] {
            let (oc, search, indexer) = indexed_session_with_parts();
            forget_reply(&search, stored);

            let run = indexer.do_index(&oc, &search, Some(9999)).unwrap();

            assert_eq!(run.indexed, 1, "stored version {:?}", stored);
            assert_eq!(
                contents(&search, "oc:s1"),
                vec![
                    "question".to_string(),
                    "answer\n[Tool: shell]\nls".to_string()
                ],
                "stored version {:?}",
                stored
            );
            assert_eq!(
                stored_extractor_version(&search),
                Some(OPENCODE_EXTRACTOR_VERSION)
            );
        }
    }

    /// Rows from this extraction logic, or a newer one an upgraded binary wrote, are up to
    /// date: an older binary must not rewrite them with what it can read.
    #[test]
    fn test_full_pass_skips_rows_from_the_current_or_a_newer_extractor() {
        for stored in [
            Some(OPENCODE_EXTRACTOR_VERSION),
            Some(OPENCODE_EXTRACTOR_VERSION + 1),
        ] {
            let (oc, search, indexer) = indexed_session_with_parts();
            forget_reply(&search, stored);

            let run = indexer.do_index(&oc, &search, Some(9999)).unwrap();

            assert_eq!(run.indexed, 0, "stored version {:?}", stored);
            assert_eq!(contents(&search, "oc:s1"), vec!["question".to_string()]);
            assert_eq!(stored_extractor_version(&search), stored);
        }
    }

    /// Rows indexed before model tracking have a NULL model and are re-indexed even at the
    /// current extractor version.
    #[test]
    fn test_full_pass_reindexes_rows_without_a_model() {
        let (oc, search, indexer) = indexed_session_with_parts();
        forget_reply(&search, Some(OPENCODE_EXTRACTOR_VERSION));
        search
            .execute(
                "UPDATE conversations SET model = NULL WHERE session_id = 'oc:s1'",
                [],
            )
            .unwrap();

        let run = indexer.do_index(&oc, &search, Some(9999)).unwrap();

        assert_eq!(run.indexed, 1);
        assert!(contents(&search, "oc:s1").contains(&"answer\n[Tool: shell]\nls".to_string()));
    }

    /// Replies stored where this indexer does not look add up across a run to the warning,
    /// including from a session left with nothing to index; the same replies read from parts
    /// do not.
    #[test]
    fn test_run_counts_replies_it_could_not_read() {
        let unread = oc_db();
        let parts = oc_db_with_parts();
        for oc in [&unread, &parts] {
            oc.execute(
                "INSERT INTO session_v2 VALUES ('s2', 'p1', 'T2', '/repo', 100, 300)",
                [],
            )
            .unwrap();
        }
        for i in 0..UNREADABLE_CHECK_MIN_ROWS {
            let id = format!("r{}", i);
            for oc in [&unread, &parts] {
                oc.execute(
                    "INSERT INTO session_message VALUES (?, 's2', 'assistant', ?, 170, 300, '{\"content\":[]}')",
                    rusqlite::params![id, i as i64],
                )
                .unwrap();
            }
            parts
                .execute(
                    "INSERT INTO session_part VALUES (?, 's2', 0, 'text', NULL, 170, 300, '{\"type\":\"text\",\"text\":\"reply\"}')",
                    [&id],
                )
                .unwrap();
        }

        let run = test_indexer()
            .do_index(&unread, &search_db(), None)
            .unwrap();
        assert!(unreadable_warning(&run.read).is_some(), "{:?}", run.read);

        let run = test_indexer().do_index(&parts, &search_db(), None).unwrap();
        assert!(unreadable_warning(&run.read).is_none(), "{:?}", run.read);
    }

    fn read_stats(user: usize, assistant: usize, empty: usize, text: usize) -> ReadStats {
        ReadStats {
            user_rows: user,
            assistant_rows: assistant,
            empty_assistant_rows: empty,
            text_assistant_rows: text,
        }
    }

    #[test]
    fn test_unreadable_warning_rules() {
        let warns = |read: ReadStats| unreadable_warning(&read).is_some();
        // A normal run: a few aborted or reasoning-only replies, many tool-only steps.
        assert!(!warns(read_stats(5_000, 19_838, 34, 6_000)));
        // Every reply empty, as when OpenCode moved parts out of `content[]`.
        assert!(warns(read_stats(1_400, 19_922, 19_922, 0)));
        // Most replies empty.
        assert!(warns(read_stats(0, 20, 11, 9)));
        assert!(!warns(read_stats(0, 20, 10, 10)));
        // Text gone while tool calls still read.
        assert!(warns(read_stats(100, 400, 30, 0)));
        // Assistant rows gone entirely.
        assert!(warns(read_stats(UNREADABLE_CHECK_MIN_USER_ROWS, 0, 0, 0)));
        // Too few rows to judge: one short session.
        assert!(!warns(read_stats(
            UNREADABLE_CHECK_MIN_USER_ROWS - 1,
            0,
            0,
            0
        )));
        assert!(!warns(read_stats(1, UNREADABLE_CHECK_MIN_ROWS - 1, 19, 0)));
    }

    fn write_oc_db(path: &std::path::Path) {
        let src = oc_db();
        src.execute("VACUUM INTO ?", [path.to_string_lossy()])
            .unwrap();
    }

    #[test]
    fn test_opencode_db_path_with_uri_metacharacters() {
        let dir = tempfile::tempdir().unwrap();
        let oc_dir = dir.path().join("a#b?c%41");
        std::fs::create_dir_all(&oc_dir).unwrap();
        let oc_path = oc_dir.join("opencode.db");
        write_oc_db(&oc_path);

        let search_path = dir.path().join("search.db");
        crate::schema::init_schema(&db::connect(search_path.to_str().unwrap(), false).unwrap())
            .unwrap();
        let indexer = OpenCodeIndexer::new(search_path.to_str(), oc_path.to_str(), true);
        assert_eq!(indexer.scan_and_index(None).unwrap(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_unopenable_opencode_db_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let oc_path = dir.path().join("opencode.db");
        write_oc_db(&oc_path);
        std::fs::set_permissions(&oc_path, std::fs::Permissions::from_mode(0o000)).unwrap();

        let search_path = dir.path().join("search.db");
        let indexer = OpenCodeIndexer::new(search_path.to_str(), oc_path.to_str(), true);
        let result = indexer.scan_and_index(None);
        std::fs::set_permissions(&oc_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            result.is_err(),
            "expected an error, got {:?}",
            result.map(|_| ())
        );
    }

    #[test]
    fn test_get_opencode_db_path_default() {
        // Temporarily remove OPENCODE_HOME if set
        let orig = std::env::var("OPENCODE_HOME").ok();
        std::env::remove_var("OPENCODE_HOME");

        let path = get_opencode_db_path();
        assert_eq!(path, "~/.local/share/opencode/opencode.db");

        // Restore
        if let Some(val) = orig {
            std::env::set_var("OPENCODE_HOME", val);
        }
    }

    #[test]
    fn test_oc_prefix() {
        assert_eq!(OC_PREFIX, "oc:");
    }
}
