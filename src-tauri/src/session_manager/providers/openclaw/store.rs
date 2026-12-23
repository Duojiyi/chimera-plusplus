//! Read-only OpenClaw agent stores. Adapted from farion1231/cc-switch 411687cdb2 (MIT).
//! Previews, transcripts and deferred content use the same active branch.

use std::io::Read;
use std::path::Path;

use rusqlite::{types::ValueRef, Connection, OpenFlags};
use serde_json::Value;

use super::super::pi_blocks::{EntryRef, PiTranscript};
use super::{is_agent_store, SessionHead, HEAD_RECORDS, PROVIDER_ID, SQLITE_SOURCE_PREFIX};
use crate::session_manager::{
    content::{self, SourceLocation, MAX_TEXT_BYTES},
    model::EventKind,
    SessionMessage, SessionMeta,
};

fn open_store(path: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("无法打开 OpenClaw 会话库：{e}"))
}

pub(super) fn scan_store(root: &Path, path: &Path) -> Result<Vec<SessionMeta>, String> {
    let (root, db) = content::resolve_under_roots(PROVIDER_ID, path, &[root.to_owned()])?;
    if !is_agent_store(&root, &db) {
        return Err("OpenClaw 会话库路径不匹配".into());
    }
    let conn = open_store(&db)?;
    scan_sqlite(&conn, path).map_err(|e| e.to_string())
}

fn scan_sqlite(conn: &Connection, path: &Path) -> rusqlite::Result<Vec<SessionMeta>> {
    // A reset retains previous windows. Only the current window inherits the
    // node's label and activity timestamp.
    let mut query = conn.prepare(
        "SELECT w.session_id,
                CASE WHEN n.current_session_id = w.session_id
                     THEN COALESCE(NULLIF(TRIM(n.label), ''), NULLIF(TRIM(n.display_name), ''))
                END,
                NULLIF(TRIM(w.display_name), ''),
                CASE WHEN n.current_session_id = w.session_id THEN n.last_activity_at END,
                w.created_at, w.updated_at
         FROM session_windows w
         LEFT JOIN session_nodes n ON n.session_key = w.session_key
         WHERE w.session_id <> '' AND EXISTS
             (SELECT 1 FROM transcript_events e WHERE e.session_id = w.session_id)",
    )?;
    let mut sessions = Vec::new();
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let session_id: String = row.get(0)?;
        let node_name: Option<String> = row.get(1)?;
        let window_name: Option<String> = row.get(2)?;
        let activity: Option<i64> = row.get(3)?;
        let created: Option<i64> = row.get(4)?;
        let updated: Option<i64> = row.get(5)?;
        let mut head = SessionHead::default();
        visit_events(conn, &session_id, HEAD_RECORDS as i64, None, |_, event| {
            if let StoredEvent::Json(text) = event {
                if let Ok(value) = serde_json::from_str(&text) {
                    head.push(&value);
                }
            }
        })?;
        sessions.push(SessionMeta {
            provider_id: PROVIDER_ID.into(),
            title: head.title(node_name.or(window_name).as_deref()),
            summary: head.summary(),
            created_at: head.created_at.or(created),
            last_active_at: activity.or(updated).or(created),
            project_dir: head.cwd,
            source_path: Some(format!(
                "{SQLITE_SOURCE_PREFIX}{}:{session_id}",
                path.display()
            )),
            resume_command: None,
            archived: false,
            session_id,
        });
    }
    Ok(sessions)
}

enum StoredEvent {
    Json(String),
    Archived,
    Unreadable,
}

pub(super) const UNREADABLE_NOTICE: &str =
    "部分 OpenClaw 记录已损坏或超过读取上限，当前会话内容不完整。";

fn decode_event(json: ValueRef<'_>, compressed: ValueRef<'_>) -> StoredEvent {
    let text = match (json, compressed) {
        (ValueRef::Null, ValueRef::Null) => return StoredEvent::Archived,
        (ValueRef::Text(bytes), _) if bytes.len() as u64 <= MAX_TEXT_BYTES => {
            std::str::from_utf8(bytes).ok().map(str::to_owned)
        }
        (ValueRef::Null, ValueRef::Blob(bytes)) if bytes.len() as u64 <= MAX_TEXT_BYTES => {
            decompress_event(bytes, MAX_TEXT_BYTES)
        }
        _ => None,
    };
    text.map_or(StoredEvent::Unreadable, StoredEvent::Json)
}

fn decompress_event(bytes: &[u8], limit: u64) -> Option<String> {
    let mut reader = zstd::stream::read::Decoder::new(bytes).ok()?;
    reader.window_log_max(25).ok()?; // Cap the decoder's history at 32 MiB too.
    let mut text = String::new();
    let size = reader.take(limit + 1).read_to_string(&mut text).ok()?;
    (size as u64 <= limit).then_some(text)
}

/// Older stores lack the active index. A session with no index rows yet also
/// falls back to sequence order. Never silently fall back on a query error.
fn has_active_index(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    let exists: bool = conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_transcript_active_events')")?
        .query_row([], |row| row.get(0))?;
    if !exists {
        return Ok(false);
    }
    conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM session_transcript_active_events WHERE session_id=?1)",
    )?
    .query_row([session], |row| row.get(0))
}

fn visit_events(
    conn: &Connection,
    session: &str,
    limit: i64,
    only_seq: Option<i64>,
    mut visit: impl FnMut(i64, StoredEvent),
) -> rusqlite::Result<()> {
    let sql = if has_active_index(conn, session)? {
        "SELECT e.seq, e.event_json, e.event_zstd
         FROM session_transcript_active_events a
         JOIN transcript_events e ON e.session_id = a.session_id AND e.seq = a.event_seq
         WHERE a.session_id = ?1 AND (?3 IS NULL OR a.event_seq = ?3)
         ORDER BY a.active_position LIMIT ?2"
    } else {
        "SELECT seq, event_json, event_zstd FROM transcript_events
         WHERE session_id = ?1 AND (?3 IS NULL OR seq = ?3)
         ORDER BY seq LIMIT ?2"
    };
    let mut query = conn.prepare_cached(sql)?;
    let mut rows = query.query(rusqlite::params![session, limit, only_seq])?;
    while let Some(row) = rows.next()? {
        visit(row.get(0)?, decode_event(row.get_ref(1)?, row.get_ref(2)?));
    }
    Ok(())
}

pub(crate) fn read_event_json(conn: &Connection, session: &str, seq: &str) -> Option<String> {
    let tx = conn.unchecked_transaction().ok()?;
    let mut result = None;
    visit_events(&tx, session, 1, Some(seq.parse().ok()?), |_, event| {
        if let StoredEvent::Json(text) = event {
            result = Some(text);
        }
    })
    .ok()?;
    result
}

pub(crate) fn load_messages_sqlite(source: &str) -> Result<Vec<SessionMessage>, String> {
    let validated = content::validate_source(PROVIDER_ID, source)?;
    let SourceLocation::Sqlite { db, session_id } = validated.location else {
        return Err("无效的 OpenClaw 会话库".into());
    };
    let conn = open_store(&db)?;
    transcript_from_store(&conn, &session_id).map_err(|e| format!("无法读取 OpenClaw 会话：{e}"))
}

pub(super) fn transcript_from_store(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<Vec<SessionMessage>> {
    let tx = conn.unchecked_transaction()?;
    let mut transcript = PiTranscript::new();
    let mut archived = false;
    let mut unreadable = false;
    visit_events(&tx, session, -1, None, |seq, event| {
        match event {
            StoredEvent::Json(text) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
                    transcript.push_entry(&value, EntryRef::OpenClawEvent(seq), id);
                    return;
                }
            }
            StoredEvent::Archived => {
                if !archived {
                    archived = true;
                    transcript.push_notice(
                        EventKind::ColdStorage,
                        "部分消息已由 OpenClaw 归档，请在 OpenClaw 中查看。",
                    );
                }
                return;
            }
            StoredEvent::Unreadable => {}
        }
        if !unreadable {
            unreadable = true;
            transcript.push_notice(EventKind::Other, UNREADABLE_NOTICE);
        }
    })?;
    Ok(transcript.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_event_limit_is_inclusive_and_never_returns_a_partial_event() {
        let encoded = zstd::stream::encode_all("你好".as_bytes(), 1).unwrap();
        assert_eq!(decompress_event(&encoded, 6).as_deref(), Some("你好"));
        assert!(decompress_event(&encoded, 5).is_none());
        assert!(decompress_event(b"invalid", 1024).is_none());
    }

    #[test]
    fn preview_and_deferred_reads_follow_the_same_active_branch_as_messages() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session_nodes(session_key, current_session_id, label, display_name, last_activity_at);
             CREATE TABLE session_windows(session_id, session_key, display_name, created_at, updated_at);
             CREATE TABLE transcript_events(session_id, seq, event_json, event_zstd);
             CREATE TABLE session_transcript_active_events(session_id, active_position, event_seq);
             INSERT INTO session_windows VALUES ('s', 'key', NULL, 10, 50);
             INSERT INTO session_transcript_active_events VALUES ('s', 0, 2);",
        ).unwrap();
        for (seq, text) in [(1, "rewound"), (2, "current")] {
            let msg =
                serde_json::json!({"type":"message", "message":{"role":"user","content":text}});
            conn.execute(
                "INSERT INTO transcript_events VALUES ('s', ?1, ?2, NULL)",
                (seq, msg.to_string()),
            )
            .unwrap();
        }
        let rows = scan_sqlite(&conn, Path::new("openclaw-agent.sqlite")).unwrap();
        assert_eq!(rows[0].title.as_deref(), Some("current"));
        assert_eq!(rows[0].summary.as_deref(), Some("current"));
        assert_eq!(
            transcript_from_store(&conn, "s").unwrap()[0].content,
            "current"
        );
        assert!(read_event_json(&conn, "s", "1").is_none());
    }
}
