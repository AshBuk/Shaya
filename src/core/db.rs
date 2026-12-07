// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! The SQLite database with all user text and its search index.
//!
//! Every process and every background task opens its own connection with [`open`];
//! WAL lets them read in parallel, and SQLite orders the writes. A write goes
//! through [`write`], which takes the write lock before the first read: a deferred
//! transaction that reads and then writes fails at once when another connection
//! committed in between, and the busy timeout does not help it.
//!
//! The `search` table is FTS5 with its own copy of the text, kept by triggers in
//! the same transaction as the write. Its rowid is the source row ID shifted left
//! by [`KIND_BITS`] with the [`Kind`] in the low bits, so a trigger finds the row
//! of a changed source without a scan.

use crate::core::utils;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};
use std::fs::OpenOptions;
use std::ops::Range;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a connection waits for another one's write lock
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA_VERSION: i32 = 1;

/// The project every row belongs to until the user picks another
pub const PERSONAL: i64 = 1;

/// Low bits of a `search` rowid that hold the [`Kind`]
const KIND_BITS: u32 = 3;

const SCHEMA: &str = "
CREATE TABLE project (
    -- Never reused: MCP connections and screenshot permissions hold the ID
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    mcp_access INTEGER NOT NULL DEFAULT 0,
    capture_access INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO project (id, name) VALUES (1, 'Personal');

CREATE TABLE conversation (
    id INTEGER PRIMARY KEY,
    project INTEGER NOT NULL DEFAULT 1 REFERENCES project (id),
    title TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE message (
    id INTEGER PRIMARY KEY,
    conversation INTEGER NOT NULL REFERENCES conversation (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'system')),
    body TEXT NOT NULL,
    UNIQUE (conversation, position)
) STRICT;

CREATE VIRTUAL TABLE search USING fts5 (
    body, kind UNINDEXED, project UNINDEXED,
    tokenize = 'trigram remove_diacritics 1'
);

CREATE TRIGGER message_search_insert AFTER INSERT ON message BEGIN
    INSERT INTO search (rowid, body, kind, project)
    SELECT (new.id << 3) | 1, new.body, 1, project FROM conversation WHERE id = new.conversation;
END;
CREATE TRIGGER message_search_update AFTER UPDATE OF body ON message BEGIN
    UPDATE search SET body = new.body WHERE rowid = (new.id << 3) | 1;
END;
CREATE TRIGGER message_search_delete AFTER DELETE ON message BEGIN
    DELETE FROM search WHERE rowid = (old.id << 3) | 1;
END;
CREATE TRIGGER conversation_search_insert AFTER INSERT ON conversation BEGIN
    INSERT INTO search (rowid, body, kind, project)
    VALUES ((new.id << 3) | 5, new.title, 5, new.project);
END;
CREATE TRIGGER conversation_search_title AFTER UPDATE OF title ON conversation BEGIN
    UPDATE search SET body = new.title WHERE rowid = (new.id << 3) | 5;
END;
CREATE TRIGGER conversation_search_project AFTER UPDATE OF project ON conversation BEGIN
    UPDATE search SET project = new.project
    WHERE rowid = (new.id << 3) | 5
       OR rowid IN (SELECT (id << 3) | 1 FROM message WHERE conversation = new.id);
END;
CREATE TRIGGER conversation_search_delete AFTER DELETE ON conversation BEGIN
    DELETE FROM search WHERE rowid = (old.id << 3) | 5;
END;

CREATE TABLE note (
    id INTEGER PRIMARY KEY,
    project INTEGER NOT NULL DEFAULT 1 REFERENCES project (id),
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TRIGGER note_search_insert AFTER INSERT ON note BEGIN
    INSERT INTO search (rowid, body, kind, project)
    VALUES ((new.id << 3) | 2, new.title || char(10) || new.body, 2, new.project);
END;
CREATE TRIGGER note_search_update AFTER UPDATE OF title, body, project ON note BEGIN
    UPDATE search SET body = new.title || char(10) || new.body, project = new.project
    WHERE rowid = (new.id << 3) | 2;
END;
CREATE TRIGGER note_search_delete AFTER DELETE ON note BEGIN
    DELETE FROM search WHERE rowid = (old.id << 3) | 2;
END;

CREATE TABLE meeting (
    id INTEGER PRIMARY KEY,
    project INTEGER NOT NULL DEFAULT 1 REFERENCES project (id),
    dir TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    duration_secs INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL CHECK (status IN
        ('recording', 'converting', 'completed', 'transcribing', 'transcribed', 'analyzed')),
    has_mic INTEGER NOT NULL,
    last_error TEXT,
    analysis TEXT
) STRICT;

CREATE TABLE segment (
    id INTEGER PRIMARY KEY,
    meeting INTEGER NOT NULL REFERENCES meeting (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    start_secs REAL NOT NULL,
    source TEXT CHECK (source IN ('system', 'mic')),
    body TEXT NOT NULL,
    UNIQUE (meeting, position)
) STRICT;

CREATE TRIGGER segment_search_insert AFTER INSERT ON segment BEGIN
    INSERT INTO search (rowid, body, kind, project)
    SELECT (new.id << 3) | 3, new.body, 3, project FROM meeting WHERE id = new.meeting;
END;
CREATE TRIGGER segment_search_update AFTER UPDATE OF body ON segment BEGIN
    UPDATE search SET body = new.body WHERE rowid = (new.id << 3) | 3;
END;
CREATE TRIGGER segment_search_delete AFTER DELETE ON segment BEGIN
    DELETE FROM search WHERE rowid = (old.id << 3) | 3;
END;

CREATE TRIGGER meeting_search_insert AFTER INSERT ON meeting BEGIN
    INSERT INTO search (rowid, body, kind, project)
    VALUES ((new.id << 3) | 6, new.title, 6, new.project);
    INSERT INTO search (rowid, body, kind, project)
    SELECT (new.id << 3) | 4, new.analysis, 4, new.project WHERE new.analysis IS NOT NULL;
END;
CREATE TRIGGER meeting_search_title AFTER UPDATE OF title ON meeting BEGIN
    UPDATE search SET body = new.title WHERE rowid = (new.id << 3) | 6;
END;
CREATE TRIGGER meeting_search_analysis AFTER UPDATE OF analysis ON meeting BEGIN
    DELETE FROM search WHERE rowid = (new.id << 3) | 4;
    INSERT INTO search (rowid, body, kind, project)
    SELECT (new.id << 3) | 4, new.analysis, 4, new.project WHERE new.analysis IS NOT NULL;
END;
CREATE TRIGGER meeting_search_project AFTER UPDATE OF project ON meeting BEGIN
    UPDATE search SET project = new.project
    WHERE rowid IN ((new.id << 3) | 4, (new.id << 3) | 6)
       OR rowid IN (SELECT (id << 3) | 3 FROM segment WHERE meeting = new.id);
END;
CREATE TRIGGER meeting_search_delete AFTER DELETE ON meeting BEGIN
    DELETE FROM search WHERE rowid IN ((old.id << 3) | 4, (old.id << 3) | 6);
END;

CREATE TABLE memory (
    id INTEGER PRIMARY KEY,
    project INTEGER NOT NULL REFERENCES project (id),
    kind TEXT NOT NULL CHECK (kind IN ('decision', 'preference', 'fact', 'open_question')),
    body TEXT NOT NULL,
    confirmed INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL DEFAULT 1,
    source TEXT,
    author TEXT NOT NULL,
    replaces INTEGER REFERENCES memory (id) ON DELETE CASCADE,
    base_revision INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE memory_revision (
    memory INTEGER NOT NULL REFERENCES memory (id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    author TEXT NOT NULL,
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (memory, revision)
) STRICT;

CREATE TRIGGER memory_search_insert AFTER INSERT ON memory BEGIN
    INSERT INTO search (rowid, body, kind, project)
    VALUES ((new.id << 3) | 7, new.body, 7, new.project);
END;
CREATE TRIGGER memory_search_update AFTER UPDATE OF body, project ON memory BEGIN
    UPDATE search SET body = new.body, project = new.project WHERE rowid = (new.id << 3) | 7;
END;
CREATE TRIGGER memory_search_delete AFTER DELETE ON memory BEGIN
    DELETE FROM search WHERE rowid = (old.id << 3) | 7;
END;
";

/// What a search hit points to. The value is stored in the `search` rowid and
/// `kind` column, so it never changes for an existing kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Message = 1,
    /// Its title and body
    Note = 2,
    /// A line of a meeting transcript
    Segment = 3,
    /// The analysis of a meeting, by the meeting ID
    Analysis = 4,
    /// The title of a conversation
    Conversation = 5,
    /// The title of a meeting
    Meeting = 6,
    /// A memory entry, proposed or confirmed. The last code [`KIND_BITS`] hold.
    Memory = 7,
}

impl Kind {
    fn from_code(code: i64) -> Option<Self> {
        match code {
            1 => Some(Self::Message),
            2 => Some(Self::Note),
            3 => Some(Self::Segment),
            4 => Some(Self::Analysis),
            5 => Some(Self::Conversation),
            6 => Some(Self::Meeting),
            7 => Some(Self::Memory),
            _ => None,
        }
    }
}

/// `shaya.db` in the user's data directory
pub fn default_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("shaya")
        .join("shaya.db")
}

/// Open the database, creating it and its directory private if missing, and
/// bring the schema up to date.
pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        utils::ensure_private_dir(dir)
            .with_context(|| format!("Failed to create {}", dir.display()))?;
    }
    // SQLite creates the -wal and -shm files with the mode of this one. Only a
    // new file is opened here: closing any descriptor of a database drops the
    // locks of every connection in this process, and another process closing
    // its connection would then delete the WAL these connections still use.
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("Failed to create {}", path.display()));
        }
        _ => {}
    }

    let mut conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let mode = enable_wal(&conn)?;
    ensure!(
        mode.eq_ignore_ascii_case("wal"),
        "{} cannot use WAL (journal mode {mode}). The database needs a local file system, not a network one.",
        path.display()
    );
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    migrate(&mut conn)?;
    Ok(conn)
}

/// Switch to WAL and return the journal mode now in use. Connections that switch
/// a new database at once get SQLITE_BUSY without the busy handler being called,
/// so the switch is retried for the busy timeout.
fn enable_wal(conn: &Connection) -> rusqlite::Result<String> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0)) {
            Err(e)
                if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            result => return result,
        }
    }
}

/// Run `change` in a transaction that holds the write lock from its start.
pub fn write<T>(
    conn: &mut Connection,
    change: impl FnOnce(&Transaction) -> Result<T>,
) -> Result<T> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = change(&tx)?;
    tx.commit()?;
    Ok(result)
}

/// Create the schema on first open. Two processes may open a new database at
/// once, so the version is read again under the write lock.
fn migrate(conn: &mut Connection) -> Result<()> {
    let version = |c: &Connection| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0));
    if version(conn)? == SCHEMA_VERSION {
        return Ok(());
    }
    write(conn, |tx| {
        match version(tx)? {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            SCHEMA_VERSION => {}
            v => bail!(
                "The database has schema version {v}, this Shaya knows up to {SCHEMA_VERSION}. Update Shaya."
            ),
        }
        Ok(())
    })
}

/// Changes when another connection, in this process or another, commits a
/// write. A write on `conn` itself leaves it as it was.
pub fn data_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

/// One search result
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub kind: Kind,
    /// Row ID in the table of `kind`
    pub id: i64,
    /// Text around the first match, the matched parts between [`MARK`]s
    pub snippet: String,
}

/// Opens and closes a matched part of a snippet. Control characters, so text
/// that contains brackets or markup cannot be taken for a mark.
pub const MARK: (&str, &str) = ("\u{2}", "\u{3}");

/// What to look for and where
pub struct Query<'a> {
    /// Words that must all occur, in any order, as substrings of the text
    pub words: &'a str,
    pub kinds: &'a [Kind],
    pub projects: &'a [i64],
    /// Only sources dated in this range, Unix milliseconds: conversation text by
    /// the conversation start, a note and a memory entry by their last change,
    /// meeting text by the meeting start
    pub dates: Option<Range<i64>>,
}

/// The time a `search` row is dated by, see [`Query::dates`]
const SOURCE_TIME: &str = "CASE
    WHEN kind = 1 THEN (SELECT c.created_at FROM message m
                        JOIN conversation c ON c.id = m.conversation WHERE m.id = search.rowid >> 3)
    WHEN kind = 2 THEN (SELECT updated_at FROM note WHERE id = search.rowid >> 3)
    WHEN kind = 3 THEN (SELECT mt.started_at FROM segment s JOIN meeting mt ON mt.id = s.meeting
                        WHERE s.id = search.rowid >> 3)
    WHEN kind IN (4, 6) THEN (SELECT started_at FROM meeting WHERE id = search.rowid >> 3)
    WHEN kind = 5 THEN (SELECT created_at FROM conversation WHERE id = search.rowid >> 3)
    WHEN kind = 7 THEN (SELECT updated_at FROM memory WHERE id = search.rowid >> 3)
END";

/// Sorts proposed memory entries after everything else: the user has not
/// confirmed them yet
const PROPOSED_LAST: &str =
    "kind = 7 AND NOT (SELECT confirmed FROM memory WHERE id = search.rowid >> 3)";

/// The hits for `query` at `ranks`, best first and proposed memory entries last,
/// each with about `snippet_chars` characters of text. A word shorter than three
/// characters cannot use the trigram index and is matched by a scan.
pub fn search(
    conn: &Connection,
    query: &Query,
    snippet_chars: usize,
    ranks: Range<usize>,
) -> Result<Vec<Hit>> {
    let words: Vec<&str> = query.words.split_whitespace().collect();
    if words.is_empty() || query.kinds.is_empty() || query.projects.is_empty() {
        return Ok(Vec::new());
    }
    let (long, short): (Vec<&str>, Vec<&str>) = words.iter().partition(|w| w.chars().count() >= 3);

    let mut sql = String::from("SELECT rowid, kind, ");
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if long.is_empty() {
        sql.push_str("body FROM search WHERE 1");
    } else {
        sql.push_str(&format!(
            "highlight(search, 0, '{}', '{}') FROM search WHERE search MATCH ?",
            MARK.0, MARK.1
        ));
        // Each word is one FTS5 string, so operators and quotes in it are plain text.
        values.push(
            long.iter()
                .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" ")
                .into(),
        );
    }
    for word in &short {
        sql.push_str(" AND body LIKE ? ESCAPE '\\'");
        values.push(
            format!(
                "%{}%",
                word.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
            .into(),
        );
    }
    let placeholders = |n| vec!["?"; n].join(", ");
    sql.push_str(&format!(
        " AND kind IN ({}) AND project IN ({})",
        placeholders(query.kinds.len()),
        placeholders(query.projects.len())
    ));
    values.extend(query.kinds.iter().map(|&k| (k as i64).into()));
    values.extend(query.projects.iter().map(|&p| p.into()));
    if let Some(dates) = &query.dates {
        sql.push_str(&format!(" AND ({SOURCE_TIME}) BETWEEN ? AND ?"));
        values.extend([dates.start.into(), (dates.end - 1).into()]);
    }
    sql.push_str(&format!(
        " ORDER BY {PROPOSED_LAST}, {}",
        if long.is_empty() {
            "rowid DESC"
        } else {
            "rank"
        }
    ));
    sql.push_str(" LIMIT ? OFFSET ?");
    values.extend([(ranks.len() as i64).into(), (ranks.start as i64).into()]);

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(values), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut hits = Vec::new();
    for row in rows {
        let (rowid, kind, marked) = row?;
        if let Some(kind) = Kind::from_code(kind) {
            hits.push(Hit {
                kind,
                id: rowid >> KIND_BITS,
                snippet: excerpt(&marked, snippet_chars),
            });
        }
    }
    Ok(hits)
}

/// About `chars` characters of `marked` from a little before its first match,
/// with an ellipsis where text was cut and no mark left open
fn excerpt(marked: &str, chars: usize) -> String {
    let text: Vec<char> = marked.chars().collect();
    let open = MARK.0.chars().next();
    let first = text.iter().position(|&c| Some(c) == open).unwrap_or(0);
    let start = first
        .saturating_sub(chars / 4)
        .min(text.len().saturating_sub(chars));
    let end = (start + chars).min(text.len());
    let mut out: String = text[start..end].iter().collect();
    if out.matches(MARK.0).count() > out.matches(MARK.1).count() {
        out.push_str(MARK.1);
    }
    if start > 0 {
        out.insert(0, '…');
    }
    if end < text.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn db_in(dir: &tempfile::TempDir) -> (Connection, PathBuf) {
        let path = dir.path().join("shaya").join("shaya.db");
        (open(&path).unwrap(), path)
    }

    fn conversation(conn: &mut Connection, project: i64, bodies: &[&str]) -> (i64, Vec<i64>) {
        write(conn, |tx| {
            tx.execute(
                "INSERT INTO conversation (project, title, created_at) VALUES (?1, 'chat', 0)",
                [project],
            )?;
            let id = tx.last_insert_rowid();
            let mut messages = Vec::new();
            for (position, body) in bodies.iter().enumerate() {
                tx.execute(
                    "INSERT INTO message (conversation, position, role, body) VALUES (?1, ?2, 'user', ?3)",
                    params![id, position as i64, body],
                )?;
                messages.push(tx.last_insert_rowid());
            }
            Ok((id, messages))
        })
        .unwrap()
    }

    fn messages(words: &str) -> Query<'_> {
        Query {
            words,
            kinds: &[Kind::Message],
            projects: &[PERSONAL],
            dates: None,
        }
    }

    fn found(conn: &Connection, query: &str) -> Vec<i64> {
        search(conn, &messages(query), 80, 0..10)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect()
    }

    #[test]
    fn a_new_database_is_private_and_in_wal_mode() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, path) = db_in(&dir);
        conversation(&mut conn, PERSONAL, &["x"]);

        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        for suffix in ["", "-wal", "-shm"] {
            assert_eq!(
                mode(Path::new(&format!("{}{suffix}", path.display()))),
                0o600,
                "{suffix}"
            );
        }
        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
    }

    #[test]
    fn opening_again_keeps_the_data() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, path) = db_in(&dir);
        let (_, messages) = conversation(&mut conn, PERSONAL, &["kept text"]);
        drop(conn);

        let conn = open(&path).unwrap();
        assert_eq!(found(&conn, "kept"), messages);
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, path) = db_in(&dir);
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(conn);

        let error = open(&path).unwrap_err().to_string();
        assert!(error.contains("Update Shaya"), "{error}");
    }

    #[test]
    fn search_follows_insert_update_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, _) = db_in(&dir);
        let (chat, messages) =
            conversation(&mut conn, PERSONAL, &["первое сообщение", "second message"]);
        assert_eq!(found(&conn, "сообщ"), [messages[0]]);

        conn.execute(
            "UPDATE message SET body = 'исправлено' WHERE id = ?1",
            [messages[0]],
        )
        .unwrap();
        assert!(found(&conn, "сообщ").is_empty());
        assert_eq!(found(&conn, "исправ"), [messages[0]]);

        conn.execute("DELETE FROM conversation WHERE id = ?1", [chat])
            .unwrap();
        assert!(found(&conn, "исправ").is_empty());
        assert!(found(&conn, "second").is_empty());
        conn.execute(
            "INSERT INTO search (search, rank) VALUES ('integrity-check', 0)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn hebrew_words_are_found_without_their_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, _) = db_in(&dir);
        let (_, messages) = conversation(&mut conn, PERSONAL, &["החלטנו לשמור במסד הנתונים"]);

        assert_eq!(found(&conn, "נתונים"), messages);
        assert_eq!(found(&conn, "מסד"), messages);
    }

    #[test]
    fn every_word_must_match_and_short_words_work() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, _) = db_in(&dir);
        let (_, messages) = conversation(
            &mut conn,
            PERSONAL,
            &["Go 1.24 release", "Go is fine", "a release"],
        );

        assert_eq!(found(&conn, "release go"), [messages[0]]);
        assert_eq!(found(&conn, "go"), [messages[1], messages[0]]);
        assert!(found(&conn, "zz").is_empty());
    }

    #[test]
    fn query_syntax_is_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, _) = db_in(&dir);
        let (_, messages) = conversation(
            &mut conn,
            PERSONAL,
            &["say \"NOT OR\" here", "100% sure_thing"],
        );

        assert_eq!(found(&conn, "\"NOT OR\""), [messages[0]]);
        assert_eq!(found(&conn, "NOT"), [messages[0]]);
        assert_eq!(found(&conn, "0%"), [messages[1]]);
        assert_eq!(found(&conn, "e_t"), [messages[1]]);
        assert!(found(&conn, "*").is_empty());
    }

    #[test]
    fn other_projects_are_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, _) = db_in(&dir);
        conn.execute("INSERT INTO project (id, name) VALUES (2, 'Work')", [])
            .unwrap();
        let (work, work_messages) = conversation(&mut conn, 2, &["shared secret"]);
        let (_, personal) = conversation(&mut conn, PERSONAL, &["shared note"]);

        assert_eq!(found(&conn, "shared"), personal);
        assert!(found(&conn, "secret").is_empty());

        conn.execute(
            "UPDATE conversation SET project = ?1 WHERE id = ?2",
            [PERSONAL, work],
        )
        .unwrap();
        assert_eq!(found(&conn, "secret"), work_messages);
    }

    #[test]
    fn a_title_follows_its_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, _) = db_in(&dir);
        let (id, _) = conversation(&mut conn, PERSONAL, &["body"]);
        let titles = |conn: &Connection, words| -> Vec<i64> {
            let query = Query {
                kinds: &[Kind::Conversation],
                ..messages(words)
            };
            let hits = search(conn, &query, 80, 0..10).unwrap();
            hits.into_iter().map(|h| h.id).collect()
        };
        assert_eq!(titles(&conn, "chat"), [id]);

        conn.execute(
            "UPDATE conversation SET title = 'budget' WHERE id = ?1",
            [id],
        )
        .unwrap();
        assert!(titles(&conn, "chat").is_empty());
        assert_eq!(titles(&conn, "budget"), [id]);

        conn.execute("INSERT INTO project (id, name) VALUES (2, 'Work')", [])
            .unwrap();
        conn.execute("UPDATE conversation SET project = 2 WHERE id = ?1", [id])
            .unwrap();
        assert!(titles(&conn, "budget").is_empty());

        conn.execute("DELETE FROM conversation WHERE id = ?1", [id])
            .unwrap();
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM search", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn a_snippet_marks_the_match() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, _) = db_in(&dir);
        conversation(&mut conn, PERSONAL, &["we chose SQLite for storage"]);

        let hit = &search(&conn, &messages("sqlite"), 80, 0..10).unwrap()[0];
        assert_eq!(hit.kind, Kind::Message);
        let marked = format!("{}SQLite{}", MARK.0, MARK.1);
        assert!(hit.snippet.contains(&marked), "{:?}", hit.snippet);
    }

    #[test]
    fn a_long_text_gives_a_snippet_around_the_match() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, _) = db_in(&dir);
        let body = format!("{} needle {}", "a".repeat(500), "b".repeat(500));
        conversation(&mut conn, PERSONAL, &[&body]);

        let hit = &search(&conn, &messages("needle"), 40, 0..10).unwrap()[0];
        let marked = format!("{}needle{}", MARK.0, MARK.1);
        assert!(hit.snippet.contains(&marked), "{:?}", hit.snippet);
        assert!(hit.snippet.starts_with('…') && hit.snippet.ends_with('…'));
        assert!(hit.snippet.chars().count() <= 42, "{:?}", hit.snippet);
    }

    #[test]
    fn a_date_range_keeps_sources_dated_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, _) = db_in(&dir);
        let (old, _) = conversation(&mut conn, PERSONAL, &["release plan"]);
        let (new, messages_new) = conversation(&mut conn, PERSONAL, &["release date"]);
        for (id, at) in [(old, 1_000), (new, 5_000)] {
            conn.execute(
                "UPDATE conversation SET created_at = ?2 WHERE id = ?1",
                [id, at],
            )
            .unwrap();
        }

        let query = Query {
            dates: Some(2_000..6_000),
            ..messages("release")
        };
        let ids: Vec<i64> = search(&conn, &query, 80, 0..10)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(ids, messages_new);
    }

    #[test]
    fn two_connections_write_without_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (_, path) = db_in(&dir);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let mut conn = open(&path).unwrap();
                    for _ in 0..25 {
                        conversation(&mut conn, PERSONAL, &["parallel"]);
                    }
                });
            }
        });
        let conn = open(&path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM message", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 100);
        assert_eq!(
            search(&conn, &messages("parallel"), 80, 0..1000)
                .unwrap()
                .len(),
            100
        );
    }

    #[test]
    fn a_new_database_opened_twice_at_once_opens_both_times() {
        for _ in 0..50 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("shaya.db");
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                let opens = [(); 2].map(|_| {
                    s.spawn(|| {
                        start.wait();
                        open(&path).map(drop)
                    })
                });
                for opened in opens {
                    opened.join().unwrap().unwrap();
                }
            });
        }
    }
}
