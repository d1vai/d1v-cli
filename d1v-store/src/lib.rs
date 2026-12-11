//! SQLite implementation of [`d1v_core::Store`]. See docs/local-daemon/ARCHITECTURE.md.
//!
//! One database file (`Paths::database`) in WAL mode, behind a single mutex. Enums and
//! nested values are stored as text using their serde (wire) representation: unit enums
//! as their bare string (`"running"` without quotes), everything else as JSON. File
//! contents recorded by the journal are content-addressed blobs under `Paths::blobs`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use d1v_core::{
    CoreError, EventLog, GrantStore, Inbox, InboxItem, Journal, JournalEntry, Leases, NewSession,
    Paths, Result, SessionPatch, SessionStore, TaskFilter, TaskRecord, TaskStore, new_id, now_ms,
};
use d1v_proto::{
    Delivery, Event, EventBody, Grant, MessageSource, Millis, SessionId, SessionInfo, SessionState,
    TaskId, TaskInfo, TaskState, TurnId,
};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

#[cfg(test)]
mod tests;

/// Number of colours in the client's tag palette.
const PALETTE_SIZE: u64 = 12;

/// A lease not renewed for this long is treated as free.
const LEASE_TTL_MS: Millis = 30 * 60 * 1000;

/// Schema migrations. Only ever append; never edit an entry that has shipped.
/// Entry `i` brings the schema from `user_version = i` to `i + 1`.
const MIGRATIONS: &[&str] = &[
    // 1: initial schema.
    r#"
    CREATE TABLE meta (
        key   TEXT PRIMARY KEY,
        value INTEGER NOT NULL
    );

    CREATE TABLE sessions (
        id         TEXT PRIMARY KEY,
        title      TEXT NOT NULL,
        cwd        TEXT NOT NULL,
        parent_id  TEXT,
        state      TEXT NOT NULL,
        preset     TEXT NOT NULL,
        engine     TEXT NOT NULL,
        provider   TEXT,
        model      TEXT NOT NULL,
        color      INTEGER NOT NULL,
        last_seq   INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX sessions_parent ON sessions(parent_id);

    CREATE TABLE events (
        session_id TEXT NOT NULL,
        seq        INTEGER NOT NULL,
        at         INTEGER NOT NULL,
        agent_path TEXT NOT NULL,
        kind       TEXT NOT NULL,
        turn_id    TEXT,
        call_id    TEXT,
        body       TEXT NOT NULL,
        PRIMARY KEY (session_id, seq)
    ) WITHOUT ROWID;
    CREATE INDEX events_call ON events(session_id, call_id) WHERE call_id IS NOT NULL;

    CREATE TABLE inbox (
        seq        INTEGER PRIMARY KEY AUTOINCREMENT,
        id         TEXT NOT NULL UNIQUE,
        session_id TEXT NOT NULL,
        source     TEXT NOT NULL,
        text       TEXT NOT NULL,
        delivery   TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
    CREATE INDEX inbox_session ON inbox(session_id, seq);

    CREATE TABLE tasks (
        id          TEXT PRIMARY KEY,
        session_id  TEXT NOT NULL,
        turn_id     TEXT,
        kind        TEXT NOT NULL,
        state       TEXT NOT NULL,
        created_at  INTEGER NOT NULL,
        ended_at    INTEGER,
        info        TEXT NOT NULL,
        pgid        INTEGER,
        start_token TEXT,
        output_path TEXT,
        env         TEXT NOT NULL
    );
    CREATE INDEX tasks_session ON tasks(session_id);
    CREATE INDEX tasks_state ON tasks(state);

    CREATE TABLE grants (
        seq        INTEGER PRIMARY KEY AUTOINCREMENT,
        id         TEXT NOT NULL UNIQUE,
        session_id TEXT,
        cwd        TEXT NOT NULL,
        tool       TEXT NOT NULL,
        pattern    TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );

    CREATE TABLE file_journal (
        seq         INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id  TEXT NOT NULL,
        turn_id     TEXT NOT NULL,
        path        TEXT NOT NULL,
        before_hash TEXT,
        after_hash  TEXT,
        at          INTEGER NOT NULL,
        UNIQUE (session_id, turn_id, path)
    );

    CREATE TABLE leases (
        path        TEXT PRIMARY KEY,
        session_id  TEXT NOT NULL,
        acquired_at INTEGER NOT NULL,
        renewed_at  INTEGER NOT NULL
    );
    CREATE INDEX leases_session ON leases(session_id);
    "#,
];

/// Where blob bytes live.
enum Blobs {
    /// `<dir>/<first two hex chars>/<hash>`.
    Dir(PathBuf),
    /// In-memory stores keep blobs in a map.
    Memory(Mutex<HashMap<String, Vec<u8>>>),
}

/// The daemon's durable state in one SQLite database.
pub struct SqliteStore {
    conn: Mutex<Connection>,
    blobs: Blobs,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Conversion helpers

fn db(error: rusqlite::Error) -> CoreError {
    match error {
        rusqlite::Error::QueryReturnedNoRows => CoreError::NotFound("row".into()),
        other => CoreError::Storage(other.to_string()),
    }
}

fn json_err(error: serde_json::Error) -> CoreError {
    CoreError::Storage(format!("json: {error}"))
}

/// Serializes a value to JSON text.
fn to_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(json_err)
}

/// Serializes a unit enum to its bare wire string.
fn to_text<T: Serialize>(value: &T) -> Result<String> {
    match serde_json::to_value(value).map_err(json_err)? {
        serde_json::Value::String(text) => Ok(text),
        other => Ok(other.to_string()),
    }
}

/// Error for a column that does not parse, raised inside a row closure.
fn column_err(col: usize, error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, Box::new(error))
}

fn json_col<T: DeserializeOwned>(row: &rusqlite::Row<'_>, col: usize) -> rusqlite::Result<T> {
    let text: String = row.get(col)?;
    serde_json::from_str(&text).map_err(|e| column_err(col, e))
}

fn text_col<T: DeserializeOwned>(row: &rusqlite::Row<'_>, col: usize) -> rusqlite::Result<T> {
    let text: String = row.get(col)?;
    serde_json::from_value(serde_json::Value::String(text)).map_err(|e| column_err(col, e))
}

fn is_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

const SESSION_COLUMNS: &str = "id, title, cwd, parent_id, state, preset, engine, provider, \
     model, color, last_seq, created_at, updated_at";

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionInfo> {
    Ok(SessionInfo {
        id: row.get(0)?,
        title: row.get(1)?,
        cwd: row.get(2)?,
        parent_id: row.get(3)?,
        state: text_col(row, 4)?,
        preset: text_col(row, 5)?,
        engine: text_col(row, 6)?,
        provider: row.get(7)?,
        model: row.get(8)?,
        color: row.get(9)?,
        last_seq: row.get::<_, i64>(10)? as u64,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

const INBOX_COLUMNS: &str = "id, session_id, source, text, delivery, created_at";

fn inbox_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InboxItem> {
    Ok(InboxItem {
        id: row.get(0)?,
        session_id: row.get(1)?,
        source: json_col(row, 2)?,
        text: row.get(3)?,
        delivery: text_col(row, 4)?,
        created_at: row.get(5)?,
    })
}

const TASK_COLUMNS: &str = "info, pgid, start_token, output_path, env";

fn task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    Ok(TaskRecord {
        info: json_col::<TaskInfo>(row, 0)?,
        pgid: row.get(1)?,
        start_token: row.get(2)?,
        output_path: row.get(3)?,
        env: json_col(row, 4)?,
    })
}

const JOURNAL_COLUMNS: &str = "session_id, turn_id, path, before_hash, after_hash, at";

fn journal_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JournalEntry> {
    Ok(JournalEntry {
        session_id: row.get(0)?,
        turn_id: row.get(1)?,
        path: row.get(2)?,
        before_hash: row.get(3)?,
        after_hash: row.get(4)?,
        at: row.get(5)?,
    })
}

fn session_in(conn: &Connection, id: &str) -> Result<SessionInfo> {
    conn.query_row(
        &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"),
        [id],
        session_row,
    )
    .optional()
    .map_err(db)?
    .ok_or_else(|| CoreError::NotFound(format!("session {id}")))
}

fn sessions_where(conn: &Connection, clause: &str, args: &[&str]) -> Result<Vec<SessionInfo>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions {clause} ORDER BY created_at, rowid"
        ))
        .map_err(db)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args), session_row)
        .map_err(db)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
}

fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db)
}

// ---------------------------------------------------------------------------
// Opening and maintenance

impl SqliteStore {
    /// Opens (creating if needed) the database at `paths.database()`, creates the blob
    /// directory and runs pending migrations.
    pub fn open(paths: &Paths) -> Result<Self> {
        fs::create_dir_all(&paths.root)?;
        fs::create_dir_all(paths.blobs())?;
        let conn = Connection::open(paths.database()).map_err(db)?;
        Self::init(conn, Blobs::Dir(paths.blobs()))
    }

    /// A throwaway store for tests; blobs are kept in memory.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(db)?;
        Self::init(conn, Blobs::Memory(Mutex::new(HashMap::new())))
    }

    fn init(mut conn: Connection, blobs: Blobs) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5)).map_err(db)?;
        // Returns the resulting mode ("memory" for in-memory databases).
        conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        })
        .map_err(db)?;
        conn.execute_batch("PRAGMA synchronous = NORMAL;")
            .map_err(db)?;
        migrate(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            blobs,
        })
    }

    /// The schema version the database is at.
    pub fn schema_version(&self) -> Result<u32> {
        let conn = self.conn.lock();
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(db)
    }

    /// Flips sessions that were `Running` or `Waiting` to `Interrupted` and returns them.
    /// The daemon calls this once at startup.
    pub fn mark_interrupted_sessions(&self) -> Result<Vec<SessionInfo>> {
        let mut conn = self.conn.lock();
        let tx = begin(&mut conn)?;
        let running = to_text(&SessionState::Running)?;
        let waiting = to_text(&SessionState::Waiting)?;
        let interrupted = to_text(&SessionState::Interrupted)?;
        let ids: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM sessions WHERE state IN (?1, ?2) ORDER BY created_at, rowid",
                )
                .map_err(db)?;
            let rows = stmt
                .query_map([&running, &waiting], |row| row.get(0))
                .map_err(db)?;
            rows.collect::<rusqlite::Result<_>>().map_err(db)?
        };
        let now = now_ms();
        let mut out = Vec::with_capacity(ids.len());
        for id in &ids {
            tx.execute(
                "UPDATE sessions SET state = ?1, updated_at = ?2 WHERE id = ?3",
                params![interrupted, now, id],
            )
            .map_err(db)?;
            out.push(session_in(&tx, id)?);
        }
        tx.commit().map_err(db)?;
        Ok(out)
    }

    /// `(turn_id, call_id)` of every `ToolCall` in the session that has no matching
    /// `ToolResult`, oldest first.
    pub fn open_tool_calls(&self, session_id: &str) -> Result<Vec<(TurnId, String)>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT c.turn_id, c.call_id FROM events c
                 WHERE c.session_id = ?1 AND c.kind = 'tool_call'
                   AND NOT EXISTS (
                     SELECT 1 FROM events r
                     WHERE r.session_id = c.session_id AND r.call_id = c.call_id
                       AND r.kind = 'tool_result')
                 ORDER BY c.seq",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map([session_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    fn blob_path(dir: &Path, hash: &str) -> PathBuf {
        dir.join(&hash[..2]).join(hash)
    }

    fn write_blob(&self, hash: &str, bytes: &[u8]) -> Result<()> {
        match &self.blobs {
            Blobs::Memory(map) => {
                map.lock()
                    .entry(hash.to_string())
                    .or_insert_with(|| bytes.to_vec());
            }
            Blobs::Dir(dir) => {
                let path = Self::blob_path(dir, hash);
                if path.exists() {
                    return Ok(());
                }
                let parent = path.parent().expect("blob path has a parent");
                fs::create_dir_all(parent)?;
                // Write then rename, so a reader never sees a partial blob.
                let tmp = parent.join(format!(".{hash}.{}", new_id("tmp")));
                fs::write(&tmp, bytes)?;
                if let Err(error) = fs::rename(&tmp, &path) {
                    let _ = fs::remove_file(&tmp);
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }
}

/// Applies every migration past the database's `user_version`, each in its own
/// transaction. Safe to call on an up-to-date database and from two processes at once.
fn migrate(conn: &mut Connection) -> Result<()> {
    loop {
        let tx = begin(conn)?;
        let version: u32 = tx
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(db)?;
        let Some(sql) = MIGRATIONS.get(version as usize) else {
            if version as usize > MIGRATIONS.len() {
                return Err(CoreError::Storage(format!(
                    "database schema version {version} is newer than this daemon ({})",
                    MIGRATIONS.len()
                )));
            }
            return Ok(());
        };
        tx.execute_batch(sql).map_err(db)?;
        tx.pragma_update(None, "user_version", version + 1)
            .map_err(db)?;
        tx.commit().map_err(db)?;
    }
}

// ---------------------------------------------------------------------------
// SessionStore

impl SessionStore for SqliteStore {
    fn create_session(&self, new: NewSession) -> Result<SessionInfo> {
        let mut conn = self.conn.lock();
        let tx = begin(&mut conn)?;
        let created: u64 = tx
            .query_row(
                "SELECT value FROM meta WHERE key = 'sessions_created'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(db)?
            .unwrap_or(0) as u64;
        tx.execute(
            "INSERT INTO meta(key, value) VALUES ('sessions_created', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [(created + 1) as i64],
        )
        .map_err(db)?;
        let now = now_ms();
        let info = SessionInfo {
            id: new_id("ses"),
            title: new.title,
            cwd: new.cwd,
            parent_id: new.parent_id,
            state: SessionState::Idle,
            preset: new.preset,
            engine: new.engine,
            provider: new.provider,
            model: new.model,
            color: (created % PALETTE_SIZE) as u8,
            last_seq: 0,
            created_at: now,
            updated_at: now,
        };
        tx.execute(
            &format!(
                "INSERT INTO sessions({SESSION_COLUMNS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
            ),
            params![
                info.id,
                info.title,
                info.cwd,
                info.parent_id,
                to_text(&info.state)?,
                to_text(&info.preset)?,
                to_text(&info.engine)?,
                info.provider,
                info.model,
                info.color,
                info.last_seq as i64,
                info.created_at,
                info.updated_at,
            ],
        )
        .map_err(db)?;
        tx.commit().map_err(db)?;
        Ok(info)
    }

    fn session(&self, id: &str) -> Result<SessionInfo> {
        session_in(&self.conn.lock(), id)
    }

    fn sessions(&self, include_archived: bool) -> Result<Vec<SessionInfo>> {
        let conn = self.conn.lock();
        if include_archived {
            sessions_where(&conn, "", &[])
        } else {
            let archived = to_text(&SessionState::Archived)?;
            sessions_where(&conn, "WHERE state != ?1", &[&archived])
        }
    }

    fn update_session(&self, id: &str, patch: SessionPatch) -> Result<SessionInfo> {
        let mut conn = self.conn.lock();
        let tx = begin(&mut conn)?;
        let mut info = session_in(&tx, id)?;
        if let Some(title) = patch.title {
            info.title = title;
        }
        if let Some(cwd) = patch.cwd {
            info.cwd = cwd;
        }
        if let Some(state) = patch.state {
            info.state = state;
        }
        if let Some(preset) = patch.preset {
            info.preset = preset;
        }
        if let Some(provider) = patch.provider {
            info.provider = provider;
        }
        if let Some(model) = patch.model {
            info.model = model;
        }
        info.updated_at = now_ms();
        tx.execute(
            "UPDATE sessions SET title = ?1, cwd = ?2, state = ?3, preset = ?4, provider = ?5,
                 model = ?6, updated_at = ?7
             WHERE id = ?8",
            params![
                info.title,
                info.cwd,
                to_text(&info.state)?,
                to_text(&info.preset)?,
                info.provider,
                info.model,
                info.updated_at,
                id,
            ],
        )
        .map_err(db)?;
        tx.commit().map_err(db)?;
        Ok(info)
    }

    fn child_sessions(&self, id: &str) -> Result<Vec<SessionInfo>> {
        sessions_where(&self.conn.lock(), "WHERE parent_id = ?1", &[id])
    }
}

// ---------------------------------------------------------------------------
// EventLog

impl EventLog for SqliteStore {
    fn append_event(
        &self,
        session_id: &str,
        agent_path: &[String],
        body: EventBody,
    ) -> Result<Event> {
        let value = serde_json::to_value(&body).map_err(json_err)?;
        let field = |name: &str| value.get(name).and_then(|v| v.as_str()).map(str::to_owned);
        let kind = field("type").unwrap_or_default();
        let turn_id = field("turn_id");
        let call_id = field("call_id");
        let body_json = value.to_string();
        let path_json = to_json(&agent_path)?;

        let mut conn = self.conn.lock();
        let tx = begin(&mut conn)?;
        let last: i64 = tx
            .query_row(
                "SELECT last_seq FROM sessions WHERE id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db)?
            .ok_or_else(|| CoreError::NotFound(format!("session {session_id}")))?;
        let seq = last + 1;
        let at = now_ms();
        tx.execute(
            "INSERT INTO events(session_id, seq, at, agent_path, kind, turn_id, call_id, body)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                session_id, seq, at, path_json, kind, turn_id, call_id, body_json
            ],
        )
        .map_err(db)?;
        tx.execute(
            "UPDATE sessions SET last_seq = ?1, updated_at = ?2 WHERE id = ?3",
            params![seq, at, session_id],
        )
        .map_err(db)?;
        tx.commit().map_err(db)?;
        Ok(Event {
            session_id: session_id.to_string(),
            seq: seq as u64,
            at,
            agent_path: agent_path.to_vec(),
            body,
        })
    }

    fn events(&self, session_id: &str, after_seq: u64, limit: u32) -> Result<Vec<Event>> {
        let conn = self.conn.lock();
        // SQLite treats a negative LIMIT as no limit.
        let limit: i64 = if limit == 0 { -1 } else { limit as i64 };
        let mut stmt = conn
            .prepare(
                "SELECT session_id, seq, at, agent_path, body FROM events
                 WHERE session_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map(params![session_id, after_seq as i64, limit], |row| {
                Ok(Event {
                    session_id: row.get(0)?,
                    seq: row.get::<_, i64>(1)? as u64,
                    at: row.get(2)?,
                    agent_path: json_col(row, 3)?,
                    body: json_col(row, 4)?,
                })
            })
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }
}

// ---------------------------------------------------------------------------
// Inbox

impl Inbox for SqliteStore {
    fn push_inbox(
        &self,
        session_id: &str,
        source: MessageSource,
        text: &str,
        delivery: Delivery,
    ) -> Result<InboxItem> {
        let item = InboxItem {
            id: new_id("inb"),
            session_id: session_id.to_string(),
            source,
            text: text.to_string(),
            delivery,
            created_at: now_ms(),
        };
        let conn = self.conn.lock();
        conn.execute(
            &format!("INSERT INTO inbox({INBOX_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"),
            params![
                item.id,
                item.session_id,
                to_json(&item.source)?,
                item.text,
                to_text(&item.delivery)?,
                item.created_at,
            ],
        )
        .map_err(db)?;
        Ok(item)
    }

    fn take_inbox(&self, session_id: &str, steer_only: bool) -> Result<Vec<InboxItem>> {
        let mut conn = self.conn.lock();
        let tx = begin(&mut conn)?;
        let (clause, args): (&str, Vec<String>) = if steer_only {
            (
                "session_id = ?1 AND delivery = ?2",
                vec![session_id.to_string(), to_text(&Delivery::Steer)?],
            )
        } else {
            ("session_id = ?1", vec![session_id.to_string()])
        };
        let items = {
            let mut stmt = tx
                .prepare(&format!(
                    "SELECT {INBOX_COLUMNS} FROM inbox WHERE {clause} ORDER BY seq"
                ))
                .map_err(db)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(&args), inbox_row)
                .map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?
        };
        tx.execute(
            &format!("DELETE FROM inbox WHERE {clause}"),
            rusqlite::params_from_iter(&args),
        )
        .map_err(db)?;
        tx.commit().map_err(db)?;
        Ok(items)
    }

    fn sessions_with_inbox(&self) -> Result<Vec<SessionId>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT session_id FROM inbox GROUP BY session_id ORDER BY MIN(seq)")
            .map_err(db)?;
        let rows = stmt.query_map([], |row| row.get(0)).map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }
}

// ---------------------------------------------------------------------------
// TaskStore

fn terminal_states() -> Result<Vec<String>> {
    [
        TaskState::Succeeded,
        TaskState::Failed,
        TaskState::Stopped,
        TaskState::Lost,
    ]
    .iter()
    .inspect(|state| debug_assert!(state.is_terminal()))
    .map(to_text)
    .collect()
}

impl TaskStore for SqliteStore {
    fn put_task(&self, record: &TaskRecord) -> Result<()> {
        let info = &record.info;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO tasks(id, session_id, turn_id, kind, state, created_at, ended_at,
                 info, pgid, start_token, output_path, env)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET
                 session_id = excluded.session_id, turn_id = excluded.turn_id,
                 kind = excluded.kind, state = excluded.state,
                 created_at = excluded.created_at, ended_at = excluded.ended_at,
                 info = excluded.info, pgid = excluded.pgid,
                 start_token = excluded.start_token, output_path = excluded.output_path,
                 env = excluded.env",
            params![
                info.id,
                info.origin.session_id,
                info.origin.turn_id,
                to_text(&info.kind)?,
                to_text(&info.state)?,
                info.created_at,
                info.ended_at,
                to_json(info)?,
                record.pgid,
                record.start_token,
                record.output_path,
                to_json(&record.env)?,
            ],
        )
        .map_err(db)?;
        Ok(())
    }

    fn task(&self, id: &str) -> Result<TaskRecord> {
        let conn = self.conn.lock();
        conn.query_row(
            &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1"),
            [id],
            task_row,
        )
        .optional()
        .map_err(db)?
        .ok_or_else(|| CoreError::NotFound(format!("task {id}")))
    }

    /// An explicit `state` filter wins over `include_finished`.
    fn tasks(&self, filter: &TaskFilter) -> Result<Vec<TaskRecord>> {
        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<String> = Vec::new();
        let mut push = |clause: &str, value: String, args: &mut Vec<String>| {
            args.push(value);
            clauses.push(clause.replace('?', &format!("?{}", args.len())));
        };
        if let Some(session_id) = &filter.session_id {
            push("session_id = ?", session_id.clone(), &mut args);
        }
        if let Some(turn_id) = &filter.turn_id {
            push("turn_id = ?", turn_id.clone(), &mut args);
        }
        if let Some(kind) = &filter.kind {
            push("kind = ?", to_text(kind)?, &mut args);
        }
        if let Some(state) = &filter.state {
            push("state = ?", to_text(state)?, &mut args);
        } else if !filter.include_finished {
            for state in terminal_states()? {
                push("state != ?", state, &mut args);
            }
        }
        let clause = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {TASK_COLUMNS} FROM tasks {clause} ORDER BY created_at, rowid"
            ))
            .map_err(db)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(&args), task_row)
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    fn prune_tasks(&self, before: Millis) -> Result<Vec<TaskId>> {
        let terminal = terminal_states()?;
        let marks = (0..terminal.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let clause = format!("ended_at IS NOT NULL AND ended_at < ?1 AND state IN ({marks})");
        let mut args: Vec<rusqlite::types::Value> = vec![before.into()];
        args.extend(terminal.into_iter().map(Into::into));

        let mut conn = self.conn.lock();
        let tx = begin(&mut conn)?;
        let ids = {
            let mut stmt = tx
                .prepare(&format!(
                    "SELECT id FROM tasks WHERE {clause} ORDER BY ended_at, rowid"
                ))
                .map_err(db)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(&args), |row| row.get(0))
                .map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<TaskId>>>()
                .map_err(db)?
        };
        tx.execute(
            &format!("DELETE FROM tasks WHERE {clause}"),
            rusqlite::params_from_iter(&args),
        )
        .map_err(db)?;
        tx.commit().map_err(db)?;
        Ok(ids)
    }
}

// ---------------------------------------------------------------------------
// GrantStore

impl GrantStore for SqliteStore {
    fn add_grant(&self, grant: &Grant) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO grants(id, session_id, cwd, tool, pattern, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                grant.id,
                grant.session_id,
                grant.cwd,
                grant.tool,
                grant.pattern,
                grant.created_at,
            ],
        )
        .map_err(|error| match error {
            rusqlite::Error::SqliteFailure(e, _)
                if e.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                CoreError::Conflict(format!("grant {} already exists", grant.id))
            }
            other => db(other),
        })?;
        Ok(())
    }

    fn grants(&self) -> Result<Vec<Grant>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, cwd, tool, pattern, created_at FROM grants ORDER BY seq",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(Grant {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    cwd: row.get(2)?,
                    tool: row.get(3)?,
                    pattern: row.get(4)?,
                    created_at: row.get(5)?,
                })
            })
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    fn revoke_grant(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock();
        let n = conn
            .execute("DELETE FROM grants WHERE id = ?1", [id])
            .map_err(db)?;
        if n == 0 {
            return Err(CoreError::NotFound(format!("grant {id}")));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Journal

impl Journal for SqliteStore {
    fn record_change(
        &self,
        session_id: &str,
        turn_id: &str,
        path: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<()> {
        // Blobs first: a journal row never points at a missing blob.
        let after_hash = after.map(|bytes| self.put_blob(bytes)).transpose()?;
        let mut conn = self.conn.lock();
        let tx = begin(&mut conn)?;
        let exists = tx
            .query_row(
                "SELECT 1 FROM file_journal WHERE session_id = ?1 AND turn_id = ?2 AND path = ?3",
                params![session_id, turn_id, path],
                |_| Ok(()),
            )
            .optional()
            .map_err(db)?
            .is_some();
        if exists {
            tx.execute(
                "UPDATE file_journal SET after_hash = ?1
                 WHERE session_id = ?2 AND turn_id = ?3 AND path = ?4",
                params![after_hash, session_id, turn_id, path],
            )
            .map_err(db)?;
        } else {
            // Writing a blob under the connection lock is fine: it is the first change
            // of this path in the turn and the store serializes everything anyway.
            let before_hash = before.map(|bytes| self.put_blob(bytes)).transpose()?;
            tx.execute(
                &format!(
                    "INSERT INTO file_journal({JOURNAL_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
                ),
                params![session_id, turn_id, path, before_hash, after_hash, now_ms()],
            )
            .map_err(db)?;
        }
        tx.commit().map_err(db)?;
        Ok(())
    }

    fn journal(&self, session_id: &str, turn_id: Option<&str>) -> Result<Vec<JournalEntry>> {
        let conn = self.conn.lock();
        let (clause, args): (&str, Vec<&str>) = match turn_id {
            Some(turn_id) => (
                "session_id = ?1 AND turn_id = ?2",
                vec![session_id, turn_id],
            ),
            None => ("session_id = ?1", vec![session_id]),
        };
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {JOURNAL_COLUMNS} FROM file_journal WHERE {clause} ORDER BY seq"
            ))
            .map_err(db)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), journal_row)
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    fn blob(&self, hash: &str) -> Result<Vec<u8>> {
        if !is_hash(hash) {
            return Err(CoreError::Invalid(format!("not a blob hash: {hash}")));
        }
        let missing = || CoreError::NotFound(format!("blob {hash}"));
        match &self.blobs {
            Blobs::Memory(map) => map.lock().get(hash).cloned().ok_or_else(missing),
            Blobs::Dir(dir) => match fs::read(Self::blob_path(dir, hash)) {
                Ok(bytes) => Ok(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(missing()),
                Err(error) => Err(error.into()),
            },
        }
    }

    fn put_blob(&self, bytes: &[u8]) -> Result<String> {
        let hash = sha256_hex(bytes);
        self.write_blob(&hash, bytes)?;
        Ok(hash)
    }
}

// ---------------------------------------------------------------------------
// Leases

impl SqliteStore {
    fn try_acquire(&self, path: &str, session_id: &str) -> Result<Option<SessionId>> {
        let mut conn = self.conn.lock();
        let tx = begin(&mut conn)?;
        let now = now_ms();
        let holder: Option<(String, Millis)> = tx
            .query_row(
                "SELECT session_id, renewed_at FROM leases WHERE path = ?1",
                [path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db)?;
        if let Some((holder, renewed_at)) = holder
            && holder != session_id
            && now - renewed_at < LEASE_TTL_MS
        {
            let state: Option<SessionState> = tx
                .query_row(
                    "SELECT state FROM sessions WHERE id = ?1",
                    [&holder],
                    |row| text_col(row, 0),
                )
                .optional()
                .map_err(db)?;
            let live = matches!(state, Some(state) if state != SessionState::Archived);
            if live {
                return Ok(Some(holder));
            }
        }
        tx.execute(
            "INSERT INTO leases(path, session_id, acquired_at, renewed_at)
             VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(path) DO UPDATE SET
                 acquired_at = CASE WHEN leases.session_id = excluded.session_id
                     THEN leases.acquired_at ELSE excluded.acquired_at END,
                 session_id = excluded.session_id,
                 renewed_at = excluded.renewed_at",
            params![path, session_id, now],
        )
        .map_err(db)?;
        tx.commit().map_err(db)?;
        Ok(None)
    }
}

impl Leases for SqliteStore {
    /// On a storage error the lease is refused (fail closed) and the error text is
    /// returned in place of a holder id, since the trait has no other channel for it.
    fn acquire_lease(&self, path: &str, session_id: &str) -> std::result::Result<(), SessionId> {
        match self.try_acquire(path, session_id) {
            Ok(None) => Ok(()),
            Ok(Some(holder)) => Err(holder),
            Err(error) => Err(format!("<storage error: {error}>")),
        }
    }

    fn release_leases(&self, session_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM leases WHERE session_id = ?1", [session_id])
            .map_err(db)?;
        Ok(())
    }
}

#[cfg(test)]
impl SqliteStore {
    /// Backdates every lease, for the stale-holder test.
    fn age_leases(&self, by: Millis) {
        self.conn
            .lock()
            .execute("UPDATE leases SET renewed_at = renewed_at - ?1", [by])
            .unwrap();
    }
}
