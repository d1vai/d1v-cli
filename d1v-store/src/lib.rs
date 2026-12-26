//! SQLite implementation of [`d1v_core::Store`]. See docs/local-daemon/ARCHITECTURE.md.
//!
//! One database file (`Paths::database`) in WAL mode. Writes go through one writer
//! connection behind a mutex, each in an `IMMEDIATE` transaction (or a single
//! autocommit statement). Pure reads use a small pool of read-only connections, so
//! they neither wait for the writer nor for each other; WAL gives every new read
//! transaction the latest committed snapshot, so a read issued after a write returned
//! sees that write. In-memory stores (tests) have a single connection that serves both.
//!
//! Enums and nested values are stored as text using their serde (wire) representation:
//! unit enums as their bare string (`"running"` without quotes), everything else as
//! JSON. File contents recorded by the journal are content-addressed blobs under
//! `Paths::blobs`, written outside the writer lock.

use std::collections::HashMap;
use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Once};
use std::time::Duration;

use d1v_core::{
    CoreError, EventLog, GrantStore, ImportRecord, Inbox, InboxItem, Journal, JournalEntry, Leases,
    MessageExtras, NewSession, Paths, RestoreIntent, RestoreItem, Result, SessionPatch,
    SessionStore, TaskFilter, TaskRecord, TaskStore, UNKNOWN_CONTENT, new_id, now_ms,
};
use d1v_proto::{
    Delivery, Event, EventBody, Grant, MessageSource, Millis, SessionId, SessionInfo, SessionState,
    TaskId, TaskInfo, TaskState, TitleSource, TurnId,
};
use parking_lot::{Condvar, Mutex, MutexGuard};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, ffi, params,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

#[cfg(test)]
mod tests;

/// Number of colours in the client's tag palette.
const PALETTE_SIZE: u64 = 12;

/// A lease not renewed for this long is treated as free.
const LEASE_TTL_MS: Millis = 30 * 60 * 1000;

/// How long a connection waits for a lock held by another connection or process.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Prepared statements kept per connection. The store has about 40 distinct statements
/// (the task filter builds a handful of variants), so this keeps all of them hot.
const STATEMENT_CACHE: usize = 64;

/// Upper bound of the read-only pool; the actual size is the CPU count within 2..=8.
const MAX_READERS: usize = 8;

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
    // 2: indexes for the read paths found by `EXPLAIN QUERY PLAN` (see tests).
    r#"
    -- open_tool_calls: finds the calls by kind and matches each result by call id from
    -- the index alone. Replaces events_call, which had no kind and so made every probe
    -- read the full row (body included).
    CREATE INDEX events_kind_call ON events(session_id, kind, call_id, turn_id)
        WHERE call_id IS NOT NULL;
    DROP INDEX events_call;

    -- tasks(session_id = ?) in list order without a sort. Covers tasks_session.
    CREATE INDEX tasks_session_created ON tasks(session_id, created_at);
    DROP INDEX tasks_session;
    "#,
    // 3: generated titles with a gitmoji, and the git project a session works in.
    r#"
    ALTER TABLE sessions ADD COLUMN emoji TEXT;
    ALTER TABLE sessions ADD COLUMN title_source TEXT NOT NULL DEFAULT 'placeholder';
    -- 1 when the user chose the emoji: generated titles then keep it.
    ALTER TABLE sessions ADD COLUMN emoji_by_user INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE sessions ADD COLUMN project_root TEXT;
    ALTER TABLE sessions ADD COLUMN branch TEXT;
    -- Titles written before this version came from the client or the directory name:
    -- keep them as they are.
    UPDATE sessions SET title_source = 'user';
    "#,
    // 4: reasoning effort, and sessions working in a worktree the daemon created.
    r#"
    ALTER TABLE sessions ADD COLUMN effort TEXT;
    ALTER TABLE sessions ADD COLUMN worktree INTEGER NOT NULL DEFAULT 0;
    -- The commit the worktree's branch started from: archive removes the worktree only
    -- when nothing was committed on top of it.
    ALTER TABLE sessions ADD COLUMN worktree_base TEXT;
    "#,
    // 5: composer features: attachments and mentions on queued messages, forks, side
    // questions and linked subtasks.
    r#"
    -- JSON {"attachments": [...], "mentions": [...]}; NULL for a plain message (and
    -- for every row written before this version).
    ALTER TABLE inbox ADD COLUMN extras TEXT;
    ALTER TABLE sessions ADD COLUMN forked_from TEXT;
    ALTER TABLE sessions ADD COLUMN side_of TEXT;
    ALTER TABLE sessions ADD COLUMN report_to TEXT;
    ALTER TABLE sessions ADD COLUMN seeded_through INTEGER;
    "#,
    // 6: conversations imported from other coding agents (`sessions.import`).
    r#"
    CREATE TABLE imports (
        source       TEXT NOT NULL,
        source_id    TEXT NOT NULL,
        session_id   TEXT NOT NULL,
        cursor       INTEGER NOT NULL,
        source_mtime INTEGER NOT NULL,
        imported_at  INTEGER NOT NULL,
        PRIMARY KEY (source, source_id)
    ) WITHOUT ROWID;
    "#,
    // 7: sessions that ignore the project's own configuration (`sessions.create` with
    // `bare`).
    r#"
    ALTER TABLE sessions ADD COLUMN bare INTEGER NOT NULL DEFAULT 0;
    "#,
    // 8: restoring files with a rewind.
    r#"
    -- Unix permission bits before the change; NULL when unknown (rows written before
    -- this version, files that did not exist, Windows).
    ALTER TABLE file_journal ADD COLUMN before_mode INTEGER;
    -- 1 when something else changed the file between two changes of the same turn.
    ALTER TABLE file_journal ADD COLUMN foreign_change INTEGER NOT NULL DEFAULT 0;
    -- Restores that have begun and not ended (JSON of `RestoreIntent`).
    CREATE TABLE file_restores (
        seq    INTEGER PRIMARY KEY AUTOINCREMENT,
        id     TEXT NOT NULL UNIQUE,
        intent TEXT NOT NULL
    );
    "#,
    // 9: sessions that are planning.
    r#"
    ALTER TABLE sessions ADD COLUMN plan INTEGER NOT NULL DEFAULT 0;
    "#,
];

/// Per-connection tuning, for the writer and every reader. Each is safe for a desktop
/// app that may share the file with a second daemon process.
const TUNING: &str = "
    -- Temporary b-trees (ORDER BY / GROUP BY sorts) in RAM instead of temp files.
    PRAGMA temp_store = MEMORY;
    -- 8 MiB page cache per connection (negative = KiB). With mmap below most reads
    -- are served from the OS page cache anyway; this keeps hot interior pages local.
    PRAGMA cache_size = -8192;
    -- Read the database through a memory map of up to 256 MiB (address space, not
    -- RAM): avoids a read() syscall and a copy per page, and lets readers on several
    -- cores share the OS page cache directly. Writes still go through the WAL, so a
    -- crash cannot corrupt the file through the map. Pages past 256 MiB are read().
    PRAGMA mmap_size = 268435456;
";

/// Page size of new databases. `events` is a WITHOUT ROWID table, and SQLite keeps at
/// most ~1/4 of a page of such a row inline: with the default 4 KiB pages a 1 KiB tool
/// result spills into its own, mostly empty, overflow page (a 50k-event database was
/// 238 MB, ~4.7 KB per event). 16 KiB pages keep rows up to ~4 KB inline. Every SQLite
/// reads any page size; an existing database keeps the size it was created with.
const PAGE_SIZE: &str = "PRAGMA page_size = 16384;";

/// Writer-only settings. `journal_mode` is persistent in the file; the others apply to
/// the connection that commits and checkpoints.
const WRITER_TUNING: &str = "
    -- With WAL, NORMAL fsyncs only at checkpoints: a power loss may drop the last
    -- transactions but never corrupts the database.
    PRAGMA synchronous = NORMAL;
    -- Checkpoint the WAL back into the database when it reaches 1000 pages (~4 MiB,
    -- the SQLite default, stated so it does not drift).
    PRAGMA wal_autocheckpoint = 1000;
    -- A checkpoint cannot finish while a reader still uses old frames, so the WAL can
    -- grow under steady reads; truncate it back to 64 MiB once it is reset.
    PRAGMA journal_size_limit = 67108864;
";

/// Process-wide SQLite setup, run once before this crate opens its first connection.
///
/// SQLite keeps global allocation statistics (`SQLITE_CONFIG_MEMSTATUS`) behind one
/// process-wide mutex that every `sqlite3_malloc` takes, which serializes otherwise
/// independent reader connections: turning it off gave ~1.7x more event pages per
/// second with 8 readers in the benchmark. SQLite's recommended build options disable
/// it (`SQLITE_DEFAULT_MEMSTATUS=0`) but the bundled build leaves it on. Nothing here
/// reads the statistics (they only back `sqlite3_memory_used` and the soft heap limit).
///
/// It must run before SQLite initializes. If something else in the process initialized
/// SQLite first, the call returns `SQLITE_MISUSE` and changes nothing, which is fine.
fn configure_sqlite() {
    static CONFIGURE: Once = Once::new();
    CONFIGURE.call_once(|| {
        // SAFETY: `sqlite3_config` must not race with other SQLite calls. In the daemon
        // SQLite is only used through this crate, whose constructors all come here
        // first and wait on the `Once`; the argument matches the option's `int` type.
        unsafe {
            ffi::sqlite3_config(ffi::SQLITE_CONFIG_MEMSTATUS, 0 as std::os::raw::c_int);
        }
    });
}

/// Where blob bytes live.
enum Blobs {
    /// `<dir>/<first two hex chars>/<hash>`.
    Dir(PathBuf),
    /// In-memory stores keep blobs in a map.
    Memory(Mutex<HashMap<String, Vec<u8>>>),
}

/// The daemon's durable state in one SQLite database.
pub struct SqliteStore {
    blobs: Blobs,
    /// Read-only connections for pure reads; `None` for an in-memory store, whose
    /// reads use the writer (a private in-memory database exists per connection).
    readers: Option<ReaderPool>,
    /// Declared last so it is dropped last: the last connection to close checkpoints
    /// and removes the WAL.
    writer: Mutex<Connection>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Read-only connection pool

/// Opens connections lazily up to `max`; a caller that finds none idle and the pool
/// full waits for one to come back.
struct ReaderPool {
    path: PathBuf,
    max: usize,
    state: Mutex<PoolState>,
    returned: Condvar,
}

struct PoolState {
    idle: Vec<Connection>,
    /// Connections that exist, idle or checked out.
    open: usize,
}

impl ReaderPool {
    fn new(path: PathBuf) -> Self {
        let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            path,
            max: cpus.clamp(2, MAX_READERS),
            state: Mutex::new(PoolState {
                idle: Vec::new(),
                open: 0,
            }),
            returned: Condvar::new(),
        }
    }

    fn get(&self) -> Result<PooledConn<'_>> {
        let mut state = self.state.lock();
        loop {
            if let Some(conn) = state.idle.pop() {
                return Ok(PooledConn {
                    pool: self,
                    conn: Some(conn),
                });
            }
            if state.open < self.max {
                state.open += 1;
                // Open without holding the pool lock; give the slot back on failure.
                drop(state);
                return match open_reader(&self.path) {
                    Ok(conn) => Ok(PooledConn {
                        pool: self,
                        conn: Some(conn),
                    }),
                    Err(error) => {
                        self.state.lock().open -= 1;
                        self.returned.notify_one();
                        Err(error)
                    }
                };
            }
            self.returned.wait(&mut state);
        }
    }
}

/// A checked-out reader; goes back to the pool on drop.
struct PooledConn<'a> {
    pool: &'a ReaderPool,
    conn: Option<Connection>,
}

impl Deref for PooledConn<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn
            .as_ref()
            .expect("connection is present until drop")
    }
}

impl Drop for PooledConn<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.pool.state.lock().idle.push(conn);
            self.pool.returned.notify_one();
        }
    }
}

fn open_reader(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(db)?;
    tune(&conn)?;
    // Belt and braces: a bug that routes a write here fails instead of writing.
    conn.execute_batch("PRAGMA query_only = ON;").map_err(db)?;
    Ok(conn)
}

fn tune(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT).map_err(db)?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    conn.execute_batch(TUNING).map_err(db)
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

/// Parses a JSON column straight from SQLite's buffer, without copying it first.
fn json_col<T: DeserializeOwned>(row: &rusqlite::Row<'_>, col: usize) -> rusqlite::Result<T> {
    let text = row.get_ref(col)?.as_str()?;
    serde_json::from_str(text).map_err(|e| column_err(col, e))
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

// Column lists are macros so the SQL below can be built with `concat!` at compile time.
macro_rules! session_columns {
    () => {
        "id, title, cwd, parent_id, state, preset, engine, provider, \
         model, color, last_seq, created_at, updated_at, \
         emoji, title_source, project_root, branch, effort, worktree, \
         forked_from, side_of, report_to, seeded_through, bare, plan"
    };
}
macro_rules! inbox_columns {
    () => {
        "id, session_id, source, text, delivery, created_at, extras"
    };
}
macro_rules! task_columns {
    () => {
        "info, pgid, start_token, output_path, env"
    };
}
macro_rules! journal_columns {
    () => {
        "session_id, turn_id, path, before_hash, after_hash, at, before_mode, foreign_change"
    };
}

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
        emoji: row.get(13)?,
        title_source: text_col(row, 14)?,
        project_root: row.get(15)?,
        branch: row.get(16)?,
        effort: row
            .get::<_, Option<String>>(17)?
            .map(|text| {
                serde_json::from_value(serde_json::Value::String(text))
                    .map_err(|e| column_err(17, e))
            })
            .transpose()?,
        worktree: row.get(18)?,
        forked_from: row.get(19)?,
        side_of: row.get(20)?,
        report_to: row.get(21)?,
        seeded_through: row.get::<_, Option<i64>>(22)?.map(|seq| seq as u64),
        bare: row.get(23)?,
        plan: row.get(24)?,
    })
}

fn task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    Ok(TaskRecord {
        info: json_col::<TaskInfo>(row, 0)?,
        pgid: row.get(1)?,
        start_token: row.get(2)?,
        output_path: row.get(3)?,
        env: json_col(row, 4)?,
    })
}

fn journal_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JournalEntry> {
    Ok(JournalEntry {
        session_id: row.get(0)?,
        turn_id: row.get(1)?,
        path: row.get(2)?,
        before_hash: row.get(3)?,
        after_hash: row.get(4)?,
        at: row.get(5)?,
        before_mode: row.get(6)?,
        foreign: row.get(7)?,
    })
}

fn event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        session_id: row.get(0)?,
        seq: row.get::<_, i64>(1)? as u64,
        at: row.get(2)?,
        agent_path: json_col(row, 3)?,
        body: json_col(row, 4)?,
    })
}

// ---------------------------------------------------------------------------
// SQL. Every statement goes through `prepare_cached`. The `EXPLAIN QUERY PLAN` test
// checks the reads below.

const SQL_SESSION: &str = concat!(
    "SELECT ",
    session_columns!(),
    " FROM sessions WHERE id = ?1"
);
const SQL_SESSIONS_ALL: &str = concat!(
    "SELECT ",
    session_columns!(),
    " FROM sessions ORDER BY created_at, rowid"
);
const SQL_SESSIONS_LIVE: &str = concat!(
    "SELECT ",
    session_columns!(),
    " FROM sessions WHERE state != ?1 ORDER BY created_at, rowid"
);
const SQL_CHILD_SESSIONS: &str = concat!(
    "SELECT ",
    session_columns!(),
    " FROM sessions WHERE parent_id = ?1 ORDER BY created_at, rowid"
);
const SQL_INSERT_SESSION: &str = concat!(
    "INSERT INTO sessions(",
    session_columns!(),
    ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, \
     ?20, ?21, ?22, ?23, ?24, ?25)"
);

/// Reserves `?1` sequence numbers and returns the last one.
const SQL_BUMP_SEQ: &str = "UPDATE sessions SET last_seq = last_seq + ?1, updated_at = ?2
     WHERE id = ?3 RETURNING last_seq";
const SQL_INSERT_EVENT: &str =
    "INSERT INTO events(session_id, seq, at, agent_path, kind, turn_id, call_id, body)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
const SQL_EVENTS: &str = "SELECT session_id, seq, at, agent_path, body FROM events
     WHERE session_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3";
// Without statistics the planner prefers walking the primary key, which avoids the
// sort but reads every event of the session (bodies included); the index holds only
// the tool events, so it is forced.
const SQL_EVENTS_BEFORE: &str = "SELECT session_id, seq, at, agent_path, body FROM events
     WHERE session_id = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT ?3";
const SQL_OPEN_TOOL_CALLS: &str = "SELECT c.turn_id, c.call_id
     FROM events c INDEXED BY events_kind_call
     WHERE c.session_id = ?1 AND c.kind = 'tool_call' AND c.call_id IS NOT NULL
       AND NOT EXISTS (
         SELECT 1 FROM events r
         WHERE r.session_id = c.session_id AND r.kind = 'tool_result'
           AND r.call_id = c.call_id)
     ORDER BY c.seq";

const SQL_PUSH_INBOX: &str = concat!(
    "INSERT INTO inbox(",
    inbox_columns!(),
    ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
);
// RETURNING has no ORDER BY; callers sort on the returned seq.
const SQL_TAKE_INBOX_ALL: &str = concat!(
    "DELETE FROM inbox WHERE session_id = ?1 AND seq < COALESCE((
        SELECT min(seq) FROM inbox WHERE session_id=?1 AND coalesce(json_extract(extras,'$.route'),(SELECT json_array(provider,model) FROM sessions WHERE id=?1)) IS NOT
        (SELECT coalesce(json_extract(extras,'$.route'),(SELECT json_array(provider,model) FROM sessions WHERE id=?1)) FROM inbox WHERE session_id=?1 ORDER BY seq LIMIT 1)
    ),9223372036854775807) RETURNING seq, ",
    inbox_columns!()
);
const SQL_TAKE_INBOX_STEER: &str = concat!(
    "DELETE FROM inbox WHERE session_id = ?1 AND delivery = ?2 RETURNING seq, ",
    inbox_columns!()
);
const SQL_SESSIONS_WITH_INBOX: &str =
    "SELECT session_id FROM inbox GROUP BY session_id ORDER BY MIN(seq)";
const SQL_PENDING_INBOX: &str = concat!(
    "SELECT seq, ",
    inbox_columns!(),
    " FROM inbox WHERE session_id = ?1 ORDER BY seq"
);
const SQL_CANCEL_INBOX: &str = concat!(
    "DELETE FROM inbox WHERE session_id = ?1 AND id = ?2 RETURNING seq, ",
    inbox_columns!()
);
const SQL_PROMOTE_INBOX: &str = concat!(
    "UPDATE inbox SET delivery = ?3 WHERE session_id = ?1 AND id = ?2 RETURNING seq, ",
    inbox_columns!()
);

const SQL_PUT_TASK: &str = "INSERT INTO tasks(id, session_id, turn_id, kind, state, created_at,
         ended_at, info, pgid, start_token, output_path, env)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
     ON CONFLICT(id) DO UPDATE SET
         session_id = excluded.session_id, turn_id = excluded.turn_id,
         kind = excluded.kind, state = excluded.state,
         created_at = excluded.created_at, ended_at = excluded.ended_at,
         info = excluded.info, pgid = excluded.pgid,
         start_token = excluded.start_token, output_path = excluded.output_path,
         env = excluded.env";
const SQL_TASK: &str = concat!("SELECT ", task_columns!(), " FROM tasks WHERE id = ?1");

const SQL_ADD_GRANT: &str = "INSERT INTO grants(id, session_id, cwd, tool, pattern, created_at)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
const SQL_GRANTS: &str =
    "SELECT id, session_id, cwd, tool, pattern, created_at FROM grants ORDER BY seq";

const SQL_JOURNAL_EXISTS: &str =
    "SELECT 1 FROM file_journal WHERE session_id = ?1 AND turn_id = ?2 AND path = ?3";
const SQL_JOURNAL_UPDATE: &str = "UPDATE file_journal SET after_hash = ?1,
         foreign_change = foreign_change OR after_hash IS NOT ?5
     WHERE session_id = ?2 AND turn_id = ?3 AND path = ?4";
const SQL_JOURNAL_INSERT: &str = concat!(
    "INSERT INTO file_journal(",
    journal_columns!(),
    ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)"
);
const SQL_JOURNAL_RESTORE: &str = concat!(
    "INSERT INTO file_journal(",
    journal_columns!(),
    ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)
     ON CONFLICT(session_id, turn_id, path) DO UPDATE SET after_hash = excluded.after_hash"
);
const SQL_JOURNAL_SESSION: &str = concat!(
    "SELECT ",
    journal_columns!(),
    " FROM file_journal WHERE session_id = ?1 ORDER BY seq"
);
const SQL_JOURNAL_TURN: &str = concat!(
    "SELECT ",
    journal_columns!(),
    " FROM file_journal WHERE session_id = ?1 AND turn_id = ?2 ORDER BY seq"
);

fn session_in(conn: &Connection, id: &str) -> Result<SessionInfo> {
    conn.prepare_cached(SQL_SESSION)
        .map_err(db)?
        .query_row([id], session_row)
        .optional()
        .map_err(db)?
        .ok_or_else(|| CoreError::NotFound(format!("session {id}")))
}

fn sessions_in(conn: &Connection, sql: &str, args: &[&str]) -> Result<Vec<SessionInfo>> {
    let mut stmt = conn.prepare_cached(sql).map_err(db)?;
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
        configure_sqlite();
        fs::create_dir_all(&paths.root)?;
        fs::create_dir_all(paths.blobs())?;
        let path = paths.database();
        let conn = Connection::open(&path).map_err(db)?;
        Self::init(conn, Blobs::Dir(paths.blobs()), Some(ReaderPool::new(path)))
    }

    /// A throwaway store for tests; blobs are kept in memory.
    pub fn open_in_memory() -> Result<Self> {
        configure_sqlite();
        let conn = Connection::open_in_memory().map_err(db)?;
        Self::init(conn, Blobs::Memory(Mutex::new(HashMap::new())), None)
    }

    fn init(mut conn: Connection, blobs: Blobs, readers: Option<ReaderPool>) -> Result<Self> {
        tune(&conn)?;
        // Only takes effect while the file is still empty, so it must come before
        // `journal_mode`, which writes the header. Ignored for existing databases.
        conn.execute_batch(PAGE_SIZE).map_err(db)?;
        // Returns the resulting mode ("memory" for in-memory databases).
        conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        })
        .map_err(db)?;
        conn.execute_batch(WRITER_TUNING).map_err(db)?;
        migrate(&mut conn)?;
        Ok(Self {
            blobs,
            readers,
            writer: Mutex::new(conn),
        })
    }

    /// Runs a pure read on a pooled read-only connection (the writer for in-memory
    /// stores). Each statement starts a fresh WAL snapshot, so it sees every write that
    /// returned before it was issued.
    fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        match &self.readers {
            Some(pool) => f(&*pool.get()?),
            None => f(&self.writer.lock()),
        }
    }

    /// Runs `f` in an `IMMEDIATE` transaction on the writer and commits it.
    fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.writer.lock();
        let tx = begin(&mut conn)?;
        let out = f(&tx)?;
        tx.commit().map_err(db)?;
        Ok(out)
    }

    /// The writer, for a single autocommit statement (which takes the write lock as
    /// it starts, like `IMMEDIATE`).
    fn writer(&self) -> MutexGuard<'_, Connection> {
        self.writer.lock()
    }

    /// The schema version the database is at.
    pub fn schema_version(&self) -> Result<u32> {
        self.read(|conn| {
            conn.query_row("PRAGMA user_version", [], |row| row.get(0))
                .map_err(db)
        })
    }

    /// Flips sessions that were `Running` or `Waiting` to `Interrupted` and returns them.
    /// The daemon calls this once at startup.
    pub fn mark_interrupted_sessions(&self) -> Result<Vec<SessionInfo>> {
        let running = to_text(&SessionState::Running)?;
        let waiting = to_text(&SessionState::Waiting)?;
        let interrupted = to_text(&SessionState::Interrupted)?;
        self.write(|tx| {
            let ids: Vec<String> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT id FROM sessions WHERE state IN (?1, ?2) \
                         ORDER BY created_at, rowid",
                    )
                    .map_err(db)?;
                let rows = stmt
                    .query_map([&running, &waiting], |row| row.get(0))
                    .map_err(db)?;
                rows.collect::<rusqlite::Result<_>>().map_err(db)?
            };
            let now = now_ms();
            let mut out = Vec::with_capacity(ids.len());
            let mut update = tx
                .prepare_cached("UPDATE sessions SET state = ?1, updated_at = ?2 WHERE id = ?3")
                .map_err(db)?;
            for id in &ids {
                update.execute(params![interrupted, now, id]).map_err(db)?;
                out.push(session_in(tx, id)?);
            }
            Ok(out)
        })
    }

    /// `(turn_id, call_id)` of every `ToolCall` in the session that has no matching
    /// `ToolResult`, oldest first.
    pub fn open_tool_calls(&self, session_id: &str) -> Result<Vec<(TurnId, String)>> {
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(SQL_OPEN_TOOL_CALLS).map_err(db)?;
            let rows = stmt
                .query_map([session_id], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
        })
    }

    /// Appends several events of one session in one transaction, with consecutive
    /// sequence numbers. An empty `bodies` appends nothing and returns nothing.
    pub fn append_events(
        &self,
        session_id: &str,
        agent_path: &[String],
        bodies: Vec<EventBody>,
    ) -> Result<Vec<Event>> {
        if bodies.is_empty() {
            return Ok(Vec::new());
        }
        // Serialize before taking the lock.
        let encoded = bodies
            .iter()
            .map(EncodedEvent::new)
            .collect::<Result<Vec<_>>>()?;
        let path_json = to_json(&agent_path)?;
        let n = encoded.len() as i64;
        let (first, at) = self.write(|tx| {
            let at = now_ms();
            let last = bump_seq(tx, session_id, n, at)?;
            let first = last - n + 1;
            let mut insert = tx.prepare_cached(SQL_INSERT_EVENT).map_err(db)?;
            for (i, event) in encoded.iter().enumerate() {
                event.insert(&mut insert, session_id, first + i as i64, at, &path_json)?;
            }
            Ok((first, at))
        })?;
        Ok(bodies
            .into_iter()
            .enumerate()
            .map(|(i, body)| Event {
                session_id: session_id.to_string(),
                seq: (first + i as i64) as u64,
                at,
                agent_path: agent_path.to_vec(),
                body,
            })
            .collect())
    }

    fn blob_path(dir: &Path, hash: &str) -> PathBuf {
        dir.join(&hash[..2]).join(hash)
    }

    /// Filesystem I/O: callers do not hold the writer lock.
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
    // Fast path: an up-to-date database needs no write lock.
    let current: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(db)?;
    if current as usize == MIGRATIONS.len() {
        return Ok(());
    }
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
        self.write(|tx| {
            let created: u64 = tx
                .prepare_cached("SELECT value FROM meta WHERE key = 'sessions_created'")
                .map_err(db)?
                .query_row([], |row| row.get::<_, i64>(0))
                .optional()
                .map_err(db)?
                .unwrap_or(0) as u64;
            tx.prepare_cached(
                "INSERT INTO meta(key, value) VALUES ('sessions_created', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .map_err(db)?
            .execute([(created + 1) as i64])
            .map_err(db)?;
            let now = now_ms();
            let info = SessionInfo {
                id: new.id.unwrap_or_else(|| new_id("ses")),
                title: new.title,
                emoji: new.emoji,
                title_source: new.title_source,
                cwd: new.cwd,
                project_root: new.project_root,
                branch: new.branch,
                parent_id: new.parent_id,
                state: SessionState::Idle,
                preset: new.preset,
                engine: new.engine,
                provider: new.provider,
                model: new.model,
                effort: new.effort,
                worktree: new.worktree,
                forked_from: new.forked_from,
                side_of: new.side_of,
                report_to: new.report_to,
                seeded_through: new.seeded_through,
                bare: new.bare,
                plan: false,
                color: (created % PALETTE_SIZE) as u8,
                last_seq: 0,
                created_at: now,
                updated_at: now,
            };
            tx.prepare_cached(SQL_INSERT_SESSION)
                .map_err(db)?
                .execute(params![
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
                    info.emoji,
                    to_text(&info.title_source)?,
                    info.project_root,
                    info.branch,
                    info.effort.map(|effort| effort.as_str()),
                    info.worktree,
                    info.forked_from,
                    info.side_of,
                    info.report_to,
                    info.seeded_through.map(|seq| seq as i64),
                    info.bare,
                    info.plan,
                ])
                .map_err(db)?;
            if let Some(base) = &new.worktree_base {
                tx.prepare_cached("UPDATE sessions SET worktree_base = ?1 WHERE id = ?2")
                    .map_err(db)?
                    .execute(params![base, info.id])
                    .map_err(db)?;
            }
            Ok(info)
        })
    }

    fn session(&self, id: &str) -> Result<SessionInfo> {
        self.read(|conn| session_in(conn, id))
    }

    fn sessions(&self, include_archived: bool) -> Result<Vec<SessionInfo>> {
        if include_archived {
            self.read(|conn| sessions_in(conn, SQL_SESSIONS_ALL, &[]))
        } else {
            let archived = to_text(&SessionState::Archived)?;
            self.read(|conn| sessions_in(conn, SQL_SESSIONS_LIVE, &[&archived]))
        }
    }

    fn update_session(&self, id: &str, patch: SessionPatch) -> Result<SessionInfo> {
        self.write(|tx| {
            let mut info = session_in(tx, id)?;
            let mut patch = patch;
            let mut emoji_by_user: bool = tx
                .prepare_cached("SELECT emoji_by_user FROM sessions WHERE id = ?1")
                .map_err(db)?
                .query_row([id], |row| row.get(0))
                .map_err(db)?;
            if patch.automatic {
                if info.title_source == TitleSource::User {
                    patch.title = None;
                    patch.title_source = None;
                    patch.emoji = None;
                }
                if emoji_by_user {
                    patch.emoji = None;
                }
            }
            if let Some(title) = patch.title {
                info.title = title;
            }
            if let Some(source) = patch.title_source {
                info.title_source = source;
            }
            if let Some(emoji) = patch.emoji {
                info.emoji = Some(emoji);
                emoji_by_user |= patch.emoji_by_user;
            }
            if let Some(project_root) = patch.project_root {
                info.project_root = project_root;
            }
            if let Some(branch) = patch.branch {
                info.branch = branch;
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
            if let Some(effort) = patch.effort {
                info.effort = effort;
            }
            if let Some(plan) = patch.plan {
                info.plan = plan;
            }
            info.updated_at = now_ms();
            tx.prepare_cached(
                "UPDATE sessions SET title = ?1, cwd = ?2, state = ?3, preset = ?4,
                     provider = ?5, model = ?6, updated_at = ?7, emoji = ?9,
                     title_source = ?10, emoji_by_user = ?11, project_root = ?12,
                     branch = ?13, effort = ?14, plan = ?15
                 WHERE id = ?8",
            )
            .map_err(db)?
            .execute(params![
                info.title,
                info.cwd,
                to_text(&info.state)?,
                to_text(&info.preset)?,
                info.provider,
                info.model,
                info.updated_at,
                id,
                info.emoji,
                to_text(&info.title_source)?,
                emoji_by_user,
                info.project_root,
                info.branch,
                info.effort.map(|effort| effort.as_str()),
                info.plan,
            ])
            .map_err(db)?;
            Ok(info)
        })
    }

    fn child_sessions(&self, id: &str) -> Result<Vec<SessionInfo>> {
        self.read(|conn| sessions_in(conn, SQL_CHILD_SESSIONS, &[id]))
    }

    fn worktree_base(&self, id: &str) -> Result<Option<String>> {
        self.read(|conn| {
            conn.prepare_cached("SELECT worktree_base FROM sessions WHERE id = ?1")
                .map_err(db)?
                .query_row([id], |row| row.get(0))
                .optional()
                .map_err(db)?
                .ok_or_else(|| CoreError::NotFound(format!("session {id}")))
        })
    }

    fn imports(&self, source: &str) -> Result<Vec<ImportRecord>> {
        self.read(|conn| {
            let mut statement = conn
                .prepare_cached(
                    "SELECT source, source_id, session_id, cursor, source_mtime, imported_at
                     FROM imports WHERE source = ?1",
                )
                .map_err(db)?;
            let rows = statement
                .query_map([source], |row| {
                    Ok(ImportRecord {
                        source: row.get(0)?,
                        source_id: row.get(1)?,
                        session_id: row.get(2)?,
                        cursor: row.get(3)?,
                        source_mtime: row.get(4)?,
                        imported_at: row.get(5)?,
                    })
                })
                .map_err(db)?;
            rows.collect::<std::result::Result<Vec<_>, _>>().map_err(db)
        })
    }

    fn save_import(&self, record: &ImportRecord) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO imports
                     (source, source_id, session_id, cursor, source_mtime, imported_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    record.source,
                    record.source_id,
                    record.session_id,
                    record.cursor,
                    record.source_mtime,
                    record.imported_at
                ],
            )
            .map_err(db)?;
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// EventLog

/// The stored columns of one event body, computed outside the writer lock.
struct EncodedEvent {
    kind: String,
    turn_id: Option<String>,
    call_id: Option<String>,
    body: String,
}

impl EncodedEvent {
    fn new(body: &EventBody) -> Result<Self> {
        let value = serde_json::to_value(body).map_err(json_err)?;
        let field = |name: &str| value.get(name).and_then(|v| v.as_str()).map(str::to_owned);
        Ok(Self {
            kind: field("type").unwrap_or_default(),
            turn_id: field("turn_id"),
            call_id: field("call_id"),
            body: value.to_string(),
        })
    }

    fn insert(
        &self,
        stmt: &mut rusqlite::CachedStatement<'_>,
        session_id: &str,
        seq: i64,
        at: Millis,
        path_json: &str,
    ) -> Result<()> {
        stmt.execute(params![
            session_id,
            seq,
            at,
            path_json,
            self.kind,
            self.turn_id,
            self.call_id,
            self.body
        ])
        .map_err(db)?;
        Ok(())
    }
}

/// Reserves `n` sequence numbers of the session and returns the last one.
fn bump_seq(tx: &Transaction<'_>, session_id: &str, n: i64, at: Millis) -> Result<i64> {
    tx.prepare_cached(SQL_BUMP_SEQ)
        .map_err(db)?
        .query_row(params![n, at, session_id], |row| row.get(0))
        .optional()
        .map_err(db)?
        .ok_or_else(|| CoreError::NotFound(format!("session {session_id}")))
}

impl EventLog for SqliteStore {
    /// Two statements in one transaction: bump `last_seq` (returning it), insert.
    fn append_event(
        &self,
        session_id: &str,
        agent_path: &[String],
        body: EventBody,
    ) -> Result<Event> {
        let encoded = EncodedEvent::new(&body)?;
        let path_json = to_json(&agent_path)?;
        let (seq, at) = self.write(|tx| {
            // Taken under the lock so `at` never goes backwards as `seq` grows.
            let at = now_ms();
            let seq = bump_seq(tx, session_id, 1, at)?;
            let mut insert = tx.prepare_cached(SQL_INSERT_EVENT).map_err(db)?;
            encoded.insert(&mut insert, session_id, seq, at, &path_json)?;
            Ok((seq, at))
        })?;
        Ok(Event {
            session_id: session_id.to_string(),
            seq: seq as u64,
            at,
            agent_path: agent_path.to_vec(),
            body,
        })
    }

    fn events(&self, session_id: &str, after_seq: u64, limit: u32) -> Result<Vec<Event>> {
        // SQLite treats a negative LIMIT as no limit.
        let limit: i64 = if limit == 0 { -1 } else { limit as i64 };
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(SQL_EVENTS).map_err(db)?;
            let rows = stmt
                .query_map(params![session_id, after_seq as i64, limit], event_row)
                .map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
        })
    }

    fn events_before(&self, session_id: &str, before_seq: u64, limit: u32) -> Result<Vec<Event>> {
        let before = if before_seq == 0 {
            i64::MAX
        } else {
            before_seq as i64
        };
        let limit: i64 = if limit == 0 { -1 } else { limit as i64 };
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(SQL_EVENTS_BEFORE).map_err(db)?;
            let rows = stmt
                .query_map(params![session_id, before, limit], event_row)
                .map_err(db)?;
            let mut events = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
            events.reverse();
            Ok(events)
        })
    }

    /// One transaction for the whole batch.
    fn append_event_batch(
        &self,
        session_id: &str,
        items: Vec<(Vec<String>, EventBody)>,
    ) -> Result<Vec<Event>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let encoded = items
            .iter()
            .map(|(path, body)| Ok((to_json(path)?, EncodedEvent::new(body)?)))
            .collect::<Result<Vec<_>>>()?;
        let n = encoded.len() as i64;
        let (first, at) = self.write(|tx| {
            let at = now_ms();
            let last = bump_seq(tx, session_id, n, at)?;
            let first = last - n + 1;
            let mut insert = tx.prepare_cached(SQL_INSERT_EVENT).map_err(db)?;
            for (i, (path_json, event)) in encoded.iter().enumerate() {
                event.insert(&mut insert, session_id, first + i as i64, at, path_json)?;
            }
            Ok((first, at))
        })?;
        Ok(items
            .into_iter()
            .enumerate()
            .map(|(i, (agent_path, body))| Event {
                session_id: session_id.to_string(),
                seq: (first + i as i64) as u64,
                at,
                agent_path,
                body,
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Inbox

/// The `extras` column of an inbox row.
#[derive(Default, Serialize, serde::Deserialize)]
struct StoredExtras {
    #[serde(default)]
    route: Option<(Option<String>, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<d1v_proto::Attachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mentions: Vec<d1v_proto::Mention>,
}

impl Inbox for SqliteStore {
    fn push_inbox_with(
        &self,
        session_id: &str,
        source: MessageSource,
        text: &str,
        delivery: Delivery,
        extras: MessageExtras,
    ) -> Result<InboxItem> {
        let writer = self.writer();
        let route = writer
            .query_row(
                "SELECT provider, model FROM sessions WHERE id=?1",
                [session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(db)?;
        if let Some(target) = extras.target
            && (target.provider, target.model) != route
        {
            return Err(CoreError::Conflict(
                "Model selection changed. Confirm the model and send again.".into(),
            ));
        }
        let item = InboxItem {
            route: Some(route),
            id: new_id("inb"),
            session_id: session_id.to_string(),
            source,
            text: text.to_string(),
            delivery,
            created_at: now_ms(),
            attachments: extras.attachments,
            mentions: extras.mentions,
        };
        let source = to_json(&item.source)?;
        let delivery = to_text(&item.delivery)?;
        let extras = to_json(&StoredExtras {
            route: item.route.clone(),
            attachments: item.attachments.clone(),
            mentions: item.mentions.clone(),
        })?;
        writer
            .prepare_cached(SQL_PUSH_INBOX)
            .map_err(db)?
            .execute(params![
                item.id,
                item.session_id,
                source,
                item.text,
                delivery,
                item.created_at,
                extras,
            ])
            .map_err(db)?;
        Ok(item)
    }

    fn take_inbox(&self, session_id: &str, steer_only: bool) -> Result<Vec<InboxItem>> {
        let steer = to_text(&Delivery::Steer)?;
        let (sql, args): (&str, Vec<&str>) = if steer_only {
            (SQL_TAKE_INBOX_STEER, vec![session_id, &steer])
        } else {
            (SQL_TAKE_INBOX_ALL, vec![session_id])
        };
        // One statement: delete and return the rows.
        let mut items: Vec<(i64, InboxItem)> = {
            let conn = self.writer();
            let mut stmt = conn.prepare_cached(sql).map_err(db)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(args), inbox_row)
                .map_err(db)?;
            rows.collect::<rusqlite::Result<_>>().map_err(db)?
        };
        items.sort_unstable_by_key(|(seq, _)| *seq);
        Ok(items.into_iter().map(|(_, item)| item).collect())
    }

    fn take_steer_for(
        &self,
        session_id: &str,
        route: &(Option<String>, String),
    ) -> Result<Vec<InboxItem>> {
        let conn = self.writer();
        let mut stmt=conn.prepare_cached(concat!("DELETE FROM inbox WHERE session_id=?1 AND delivery=?2 AND json_extract(extras,'$.route')=json(?3) RETURNING seq, ",inbox_columns!())).map_err(db)?;
        let mut items = stmt
            .query_map(
                params![session_id, to_text(&Delivery::Steer)?, to_json(route)?],
                inbox_row,
            )
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        items.sort_by_key(|i| i.0);
        Ok(items.into_iter().map(|i| i.1).collect())
    }
    fn sessions_with_inbox(&self) -> Result<Vec<SessionId>> {
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(SQL_SESSIONS_WITH_INBOX).map_err(db)?;
            let rows = stmt.query_map([], |row| row.get(0)).map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
        })
    }

    fn pending_inbox(&self, session_id: &str) -> Result<Vec<InboxItem>> {
        // The writer, not a reader: a list taken right after a push, take or cancel must
        // see it, and the hub relies on that to announce the latest state last.
        let conn = self.writer();
        let mut stmt = conn.prepare_cached(SQL_PENDING_INBOX).map_err(db)?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                inbox_row(row).map(|(_, item)| item)
            })
            .map_err(db)?;
        rows.collect::<rusqlite::Result<_>>().map_err(db)
    }

    fn cancel_inbox(&self, session_id: &str, id: &str) -> Result<InboxItem> {
        let conn = self.writer();
        let mut stmt = conn.prepare_cached(SQL_CANCEL_INBOX).map_err(db)?;
        let found = stmt
            .query_map(params![session_id, id], inbox_row)
            .map_err(db)?
            .next()
            .transpose()
            .map_err(db)?;
        found
            .map(|(_, item)| item)
            .ok_or_else(|| CoreError::NotFound(format!("pending message {id}")))
    }

    fn promote_inbox(&self, session_id: &str, id: &str) -> Result<InboxItem> {
        let steer = to_text(&Delivery::Steer)?;
        let conn = self.writer();
        let mut stmt = conn.prepare_cached(SQL_PROMOTE_INBOX).map_err(db)?;
        let found = stmt
            .query_map(params![session_id, id, steer], inbox_row)
            .map_err(db)?
            .next()
            .transpose()
            .map_err(db)?;
        found
            .map(|(_, item)| item)
            .ok_or_else(|| CoreError::NotFound(format!("pending message {id}")))
    }
}

/// One inbox row as `seq, ` followed by [`inbox_columns`].
fn inbox_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, InboxItem)> {
    let seq = row.get(0)?;
    let extras: StoredExtras = match row.get::<_, Option<String>>(7)? {
        Some(text) => serde_json::from_str(&text).map_err(|e| column_err(7, e))?,
        None => StoredExtras::default(),
    };
    let item = InboxItem {
        route: extras.route,
        id: row.get(1)?,
        session_id: row.get(2)?,
        source: json_col(row, 3)?,
        text: row.get(4)?,
        delivery: text_col(row, 5)?,
        created_at: row.get(6)?,
        attachments: extras.attachments,
        mentions: extras.mentions,
    };
    Ok((seq, item))
}

// ---------------------------------------------------------------------------
// TaskStore

/// Every task state. The closure below fails to compile when a state is added, so the
/// open/terminal split stays complete.
const TASK_STATES: [TaskState; 7] = [
    TaskState::Queued,
    TaskState::Running,
    TaskState::Waiting,
    TaskState::Succeeded,
    TaskState::Failed,
    TaskState::Stopped,
    TaskState::Lost,
];
const _: fn(TaskState) = |state| match state {
    TaskState::Queued
    | TaskState::Running
    | TaskState::Waiting
    | TaskState::Succeeded
    | TaskState::Failed
    | TaskState::Stopped
    | TaskState::Lost => {}
};

/// Wire names of the (open, terminal) states.
static TASK_STATE_SETS: LazyLock<(Vec<String>, Vec<String>)> = LazyLock::new(|| {
    let name = |state: &TaskState| to_text(state).expect("task states serialize");
    let (terminal, open): (Vec<_>, Vec<_>) = TASK_STATES.iter().partition(|s| s.is_terminal());
    (
        open.into_iter().map(name).collect(),
        terminal.into_iter().map(name).collect(),
    )
});

/// `?2, ?3, ...` for `count` parameters starting at `first`.
fn placeholders(first: usize, count: usize) -> String {
    (first..first + count)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The SQL and arguments of `tasks(filter)`. An explicit `state` filter wins over
/// `include_finished`; "not finished" is `state IN (open states)` so the state index
/// serves it.
fn tasks_query(filter: &TaskFilter) -> Result<(String, Vec<String>)> {
    let mut clauses: Vec<String> = Vec::new();
    let mut args: Vec<String> = Vec::new();
    let mut push = |column: &str, value: String, args: &mut Vec<String>| {
        args.push(value);
        clauses.push(format!("{column} = ?{}", args.len()));
    };
    if let Some(session_id) = &filter.session_id {
        push("session_id", session_id.clone(), &mut args);
    }
    if let Some(turn_id) = &filter.turn_id {
        push("turn_id", turn_id.clone(), &mut args);
    }
    if let Some(kind) = &filter.kind {
        push("kind", to_text(kind)?, &mut args);
    }
    if let Some(state) = &filter.state {
        push("state", to_text(state)?, &mut args);
    } else if !filter.include_finished {
        let open = &TASK_STATE_SETS.0;
        clauses.push(format!(
            "state IN ({})",
            placeholders(args.len() + 1, open.len())
        ));
        args.extend(open.iter().cloned());
    }
    let clause = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let sql = format!(
        concat!(
            "SELECT ",
            task_columns!(),
            " FROM tasks {} ORDER BY created_at, rowid"
        ),
        clause
    );
    Ok((sql, args))
}

/// The WHERE clause and arguments of `prune_tasks(before)`.
fn prune_clause(before: Millis) -> (String, Vec<rusqlite::types::Value>) {
    let terminal = &TASK_STATE_SETS.1;
    let clause = format!(
        "ended_at IS NOT NULL AND ended_at < ?1 AND state IN ({})",
        placeholders(2, terminal.len())
    );
    let mut args: Vec<rusqlite::types::Value> = vec![before.into()];
    args.extend(terminal.iter().cloned().map(Into::into));
    (clause, args)
}

impl TaskStore for SqliteStore {
    fn put_task(&self, record: &TaskRecord) -> Result<()> {
        let info = &record.info;
        let (kind, state) = (to_text(&info.kind)?, to_text(&info.state)?);
        let (info_json, env_json) = (to_json(info)?, to_json(&record.env)?);
        self.writer()
            .prepare_cached(SQL_PUT_TASK)
            .map_err(db)?
            .execute(params![
                info.id,
                info.origin.session_id,
                info.origin.turn_id,
                kind,
                state,
                info.created_at,
                info.ended_at,
                info_json,
                record.pgid,
                record.start_token,
                record.output_path,
                env_json,
            ])
            .map_err(db)?;
        Ok(())
    }

    fn task(&self, id: &str) -> Result<TaskRecord> {
        self.read(|conn| {
            conn.prepare_cached(SQL_TASK)
                .map_err(db)?
                .query_row([id], task_row)
                .optional()
                .map_err(db)?
                .ok_or_else(|| CoreError::NotFound(format!("task {id}")))
        })
    }

    /// An explicit `state` filter wins over `include_finished`.
    fn tasks(&self, filter: &TaskFilter) -> Result<Vec<TaskRecord>> {
        let (sql, args) = tasks_query(filter)?;
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(&sql).map_err(db)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(&args), task_row)
                .map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
        })
    }

    fn prune_tasks(&self, before: Millis) -> Result<Vec<TaskId>> {
        let (clause, args) = prune_clause(before);
        self.write(|tx| {
            let ids = {
                let mut stmt = tx
                    .prepare_cached(&format!(
                        "SELECT id FROM tasks WHERE {clause} ORDER BY ended_at, rowid"
                    ))
                    .map_err(db)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(&args), |row| row.get(0))
                    .map_err(db)?;
                rows.collect::<rusqlite::Result<Vec<TaskId>>>()
                    .map_err(db)?
            };
            tx.prepare_cached(&format!("DELETE FROM tasks WHERE {clause}"))
                .map_err(db)?
                .execute(rusqlite::params_from_iter(&args))
                .map_err(db)?;
            Ok(ids)
        })
    }
}

// ---------------------------------------------------------------------------
// GrantStore

impl GrantStore for SqliteStore {
    fn add_grant(&self, grant: &Grant) -> Result<()> {
        self.writer()
            .prepare_cached(SQL_ADD_GRANT)
            .map_err(db)?
            .execute(params![
                grant.id,
                grant.session_id,
                grant.cwd,
                grant.tool,
                grant.pattern,
                grant.created_at,
            ])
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
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(SQL_GRANTS).map_err(db)?;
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
        })
    }

    fn revoke_grant(&self, id: &str) -> Result<()> {
        let n = self
            .writer()
            .prepare_cached("DELETE FROM grants WHERE id = ?1")
            .map_err(db)?
            .execute([id])
            .map_err(db)?;
        if n == 0 {
            return Err(CoreError::NotFound(format!("grant {id}")));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Journal

fn journal_exists(conn: &Connection, session_id: &str, turn_id: &str, path: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(SQL_JOURNAL_EXISTS)
        .map_err(db)?
        .query_row(params![session_id, turn_id, path], |_| Ok(()))
        .optional()
        .map_err(db)?
        .is_some())
}

impl Journal for SqliteStore {
    fn record_change(
        &self,
        session_id: &str,
        turn_id: &str,
        path: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<()> {
        self.record_change_with_mode(session_id, turn_id, path, before, after, None)
    }

    fn record_change_with_mode(
        &self,
        session_id: &str,
        turn_id: &str,
        path: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
        before_mode: Option<u32>,
    ) -> Result<()> {
        // Blobs first and outside the writer lock: a journal row never points at a
        // missing blob, and file I/O never blocks other writers.
        let after_hash = after.map(|bytes| self.put_blob(bytes)).transpose()?;
        // The before blob is only needed for the first change of the path in the turn.
        let known = self.read(|conn| journal_exists(conn, session_id, turn_id, path))?;
        let before_hash = match before {
            Some(bytes) if !known => Some(self.put_blob(bytes)?),
            Some(bytes) => Some(sha256_hex(bytes)),
            None => None,
        };
        self.write(|tx| {
            let updated = tx
                .prepare_cached(SQL_JOURNAL_UPDATE)
                .map_err(db)?
                .execute(params![after_hash, session_id, turn_id, path, before_hash])
                .map_err(db)?;
            if updated == 0 {
                if known && let (Some(bytes), Some(hash)) = (before, &before_hash) {
                    // The row was seen but is gone (not done by this crate today): its
                    // before blob was skipped above, so write it now, under the lock.
                    self.write_blob(hash, bytes)?;
                }
                tx.prepare_cached(SQL_JOURNAL_INSERT)
                    .map_err(db)?
                    .execute(params![
                        session_id,
                        turn_id,
                        path,
                        before_hash,
                        after_hash,
                        now_ms(),
                        before_mode
                    ])
                    .map_err(db)?;
            }
            Ok(())
        })
    }

    fn record_unknown(
        &self,
        session_id: &str,
        turn_id: &str,
        path: &str,
        after: Option<&[u8]>,
    ) -> Result<()> {
        let after_hash = after.map(|bytes| self.put_blob(bytes)).transpose()?;
        self.write(|tx| {
            // Not what the last change left, so a row that is there is marked `foreign`.
            let updated = tx
                .prepare_cached(SQL_JOURNAL_UPDATE)
                .map_err(db)?
                .execute(params![
                    after_hash,
                    session_id,
                    turn_id,
                    path,
                    UNKNOWN_CONTENT
                ])
                .map_err(db)?;
            if updated == 0 {
                tx.prepare_cached(SQL_JOURNAL_INSERT)
                    .map_err(db)?
                    .execute(params![
                        session_id,
                        turn_id,
                        path,
                        UNKNOWN_CONTENT,
                        after_hash,
                        now_ms(),
                        None::<u32>
                    ])
                    .map_err(db)?;
            }
            Ok(())
        })
    }

    fn journal(&self, session_id: &str, turn_id: Option<&str>) -> Result<Vec<JournalEntry>> {
        let (sql, args): (&str, Vec<&str>) = match turn_id {
            Some(turn_id) => (SQL_JOURNAL_TURN, vec![session_id, turn_id]),
            None => (SQL_JOURNAL_SESSION, vec![session_id]),
        };
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(sql).map_err(db)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(args), journal_row)
                .map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
        })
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

    fn record_restore(
        &self,
        session_id: &str,
        restore_id: &str,
        item: &RestoreItem,
        after_hash: Option<&str>,
    ) -> Result<()> {
        self.writer()
            .prepare_cached(SQL_JOURNAL_RESTORE)
            .map_err(db)?
            .execute(params![
                session_id,
                restore_id,
                item.path,
                item.from_hash,
                after_hash,
                now_ms(),
                item.from_mode
            ])
            .map_err(db)?;
        Ok(())
    }

    fn begin_restore(&self, intent: &RestoreIntent) -> Result<()> {
        let text = to_json(intent)?;
        self.writer()
            .prepare_cached("INSERT INTO file_restores(id, intent) VALUES (?1, ?2)")
            .map_err(db)?
            .execute(params![intent.id, text])
            .map_err(db)?;
        Ok(())
    }

    fn end_restore(&self, restore_id: &str) -> Result<()> {
        self.writer()
            .prepare_cached("DELETE FROM file_restores WHERE id = ?1")
            .map_err(db)?
            .execute([restore_id])
            .map_err(db)?;
        Ok(())
    }

    fn open_restores(&self) -> Result<Vec<RestoreIntent>> {
        self.read(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT intent FROM file_restores ORDER BY seq")
                .map_err(db)?;
            let rows = stmt.query_map([], |row| json_col(row, 0)).map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
        })
    }
}

// ---------------------------------------------------------------------------
// Leases

impl SqliteStore {
    fn try_acquire(&self, path: &str, session_id: &str) -> Result<Option<SessionId>> {
        let mut conn = self.writer.lock();
        let tx = begin(&mut conn)?;
        let now = now_ms();
        let holder: Option<(String, Millis)> = tx
            .prepare_cached("SELECT session_id, renewed_at FROM leases WHERE path = ?1")
            .map_err(db)?
            .query_row([path], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .map_err(db)?;
        if let Some((holder, renewed_at)) = holder
            && holder != session_id
            && now - renewed_at < LEASE_TTL_MS
        {
            let state: Option<SessionState> = tx
                .prepare_cached("SELECT state FROM sessions WHERE id = ?1")
                .map_err(db)?
                .query_row([&holder], |row| text_col(row, 0))
                .optional()
                .map_err(db)?;
            let live = matches!(state, Some(state) if state != SessionState::Archived);
            if live {
                return Ok(Some(holder));
            }
        }
        tx.prepare_cached(
            "INSERT INTO leases(path, session_id, acquired_at, renewed_at)
             VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(path) DO UPDATE SET
                 acquired_at = CASE WHEN leases.session_id = excluded.session_id
                     THEN leases.acquired_at ELSE excluded.acquired_at END,
                 session_id = excluded.session_id,
                 renewed_at = excluded.renewed_at",
        )
        .map_err(db)?
        .execute(params![path, session_id, now])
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
        self.writer()
            .prepare_cached("DELETE FROM leases WHERE session_id = ?1")
            .map_err(db)?
            .execute([session_id])
            .map_err(db)?;
        Ok(())
    }
}

#[cfg(test)]
impl SqliteStore {
    /// Backdates every lease, for the stale-holder test.
    fn age_leases(&self, by: Millis) {
        self.writer
            .lock()
            .execute("UPDATE leases SET renewed_at = renewed_at - ?1", [by])
            .unwrap();
    }
}
