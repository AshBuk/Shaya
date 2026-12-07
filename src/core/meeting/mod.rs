// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Meetings: the row and the transcript in the database, the audio in a directory
//! under [`base_dir`] that the row names. Text is written in one transaction with
//! its search entries; the audio of a deleted meeting is removed after the commit.

mod transcription;

pub use transcription::transcribe;

use crate::core::db;
use crate::core::utils;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Meeting recording status
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingStatus {
    Recording,
    Converting,
    Completed,
    Transcribing,
    Transcribed,
    Analyzed,
}

impl MeetingStatus {
    const ALL: [Self; 6] = [
        Self::Recording,
        Self::Converting,
        Self::Completed,
        Self::Transcribing,
        Self::Transcribed,
        Self::Analyzed,
    ];

    /// The value in the `status` column
    fn code(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Converting => "converting",
            Self::Completed => "completed",
            Self::Transcribing => "transcribing",
            Self::Transcribed => "transcribed",
            Self::Analyzed => "analyzed",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.code() == code)
    }
}

impl std::fmt::Display for MeetingStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Meeting {
    /// Row ID, 0 until [`add`]
    pub id: i64,
    /// Name of the audio directory under [`base_dir`]
    pub dir: String,
    pub title: String,
    pub started_at: DateTime<Utc>,
    pub duration_secs: u64,
    pub status: MeetingStatus,
    pub has_mic: bool,
    /// Latest recording, transcription or analysis failure, shown in the meeting list
    pub last_error: Option<String>,
}

impl Meeting {
    /// A meeting that starts recording now
    pub fn new(has_mic: bool) -> Self {
        let now = Utc::now();
        Self {
            id: 0,
            dir: format!("meeting-{}", now.timestamp_millis()),
            title: format!("Meeting {}", now.format("%Y-%m-%d %H:%M")),
            started_at: now,
            duration_secs: 0,
            status: MeetingStatus::Recording,
            has_mic,
            last_error: None,
        }
    }

    /// Format started_at for display
    pub fn started_at_display(&self) -> String {
        self.started_at.format("%Y-%m-%d %H:%M").to_string()
    }

    /// The audio directory
    pub fn audio_dir(&self) -> PathBuf {
        base_dir().join(&self.dir)
    }

    fn from_row(r: &Row) -> rusqlite::Result<Self> {
        let status: String = r.get(5)?;
        Ok(Self {
            id: r.get(0)?,
            dir: r.get(1)?,
            title: r.get(2)?,
            started_at: DateTime::from_timestamp_millis(r.get(3)?).unwrap_or_default(),
            duration_secs: r.get::<_, i64>(4)? as u64,
            status: MeetingStatus::from_code(&status).ok_or_else(|| {
                rusqlite::Error::InvalidColumnType(
                    5,
                    format!("status {status:?}"),
                    rusqlite::types::Type::Text,
                )
            })?,
            has_mic: r.get(6)?,
            last_error: r.get(7)?,
        })
    }
}

const COLUMNS: &str = "id, dir, title, started_at, duration_secs, status, has_mic, last_error";

/// One line of a transcript: speech of one source until another one speaks
#[derive(Debug)]
struct Line {
    /// Seconds from the start of the meeting
    start_secs: f64,
    /// `system` or `mic`, `None` when the meeting has one source
    source: Option<String>,
    text: String,
}

/// Directory with the audio of all meetings
fn base_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("shaya")
        .join("meetings")
}

/// Create the audio directory of a meeting, only the current user can enter it
pub fn prepare_dir(dir: &str) -> io::Result<PathBuf> {
    protect_base_dir()?;
    let path = base_dir().join(dir);
    utils::ensure_private_dir(&path)?;
    Ok(path)
}

fn protect_base_dir() -> io::Result<()> {
    let base = base_dir();
    if let Some(app_dir) = base.parent() {
        utils::ensure_private_dir(app_dir)?;
    }
    utils::ensure_private_dir(&base)
}

/// Restrict access to recordings from older versions. Run at startup.
pub fn protect_storage() {
    if let Err(e) = protect_base_dir() {
        tracing::warn!("Failed to protect meeting storage: {}", e);
    }
}

/// Release meetings an interrupted run left mid-operation, which the list offers
/// no action for, and remove audio directories no meeting names, left by a crash
/// before the row was saved. Run at startup, before any recording can start.
pub fn recover(conn: &mut Connection) -> Result<()> {
    recover_in(conn, &base_dir())
}

fn recover_in(conn: &mut Connection, base: &Path) -> Result<()> {
    let known: HashSet<String> = db::write(conn, |tx| {
        tx.execute(
            "UPDATE meeting SET status = 'completed', last_error = 'Interrupted when Shaya closed'
             WHERE status IN ('recording', 'converting', 'transcribing')",
            [],
        )?;
        let mut stmt = tx.prepare("SELECT dir FROM meeting")?;
        let dirs = stmt.query_map([], |r| r.get(0))?;
        Ok(dirs.collect::<rusqlite::Result<_>>()?)
    })?;
    let Ok(entries) = fs::read_dir(base) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let orphan = entry.file_type().is_ok_and(|t| t.is_dir())
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| !known.contains(name));
        if orphan {
            let path = entry.path();
            match fs::remove_dir_all(&path) {
                Ok(()) => tracing::info!("Removed audio without a meeting: {}", path.display()),
                Err(e) => tracing::warn!("Failed to remove {}: {e}", path.display()),
            }
        }
    }
    Ok(())
}

/// The meetings of `project`, newest first
pub fn list(conn: &Connection, project: i64) -> Result<Vec<Meeting>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM meeting WHERE project = ?1 ORDER BY started_at DESC, id DESC"
    ))?;
    let rows = stmt.query_map([project], Meeting::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A meeting by ID, `None` for an unknown one
fn get(conn: &Connection, id: i64) -> Result<Option<Meeting>> {
    let mut stmt = conn.prepare_cached(&format!("SELECT {COLUMNS} FROM meeting WHERE id = ?1"))?;
    Ok(stmt.query_row([id], Meeting::from_row).optional()?)
}

/// Save a new meeting in `project` and return its ID
pub fn add(conn: &mut Connection, project: i64, meeting: &Meeting) -> Result<i64> {
    db::write(conn, |tx| {
        tx.execute(
            "INSERT INTO meeting (project, dir, title, started_at, duration_secs, status, has_mic, last_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                project,
                meeting.dir,
                meeting.title,
                meeting.started_at.timestamp_millis(),
                meeting.duration_secs as i64,
                meeting.status.code(),
                meeting.has_mic,
                meeting.last_error
            ],
        )?;
        Ok(tx.last_insert_rowid())
    })
}

/// Change a meeting's duration, status or error. A deleted meeting is an error.
pub fn update(conn: &mut Connection, id: i64, change: impl FnOnce(&mut Meeting)) -> Result<()> {
    db::write(conn, |tx| {
        let mut meeting = tx
            .query_row(
                &format!("SELECT {COLUMNS} FROM meeting WHERE id = ?1"),
                [id],
                Meeting::from_row,
            )
            .optional()?
            .context("The meeting no longer exists")?;
        change(&mut meeting);
        tx.execute(
            "UPDATE meeting SET duration_secs = ?2, status = ?3, last_error = ?4 WHERE id = ?1",
            params![
                id,
                meeting.duration_secs as i64,
                meeting.status.code(),
                meeting.last_error
            ],
        )?;
        Ok(())
    })
}

/// Delete a meeting with its text, then its audio. An unknown ID is no error.
pub fn delete(conn: &mut Connection, id: i64) -> Result<()> {
    delete_in(conn, id, &base_dir())
}

fn delete_in(conn: &mut Connection, id: i64, base: &Path) -> Result<()> {
    let dir: Option<String> = db::write(conn, |tx| {
        let dir = tx
            .query_row("SELECT dir FROM meeting WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        tx.execute("DELETE FROM meeting WHERE id = ?1", [id])?;
        Ok(dir)
    })?;
    let Some(dir) = dir else { return Ok(()) };
    let path = base.join(&dir);
    if path.exists() {
        fs::remove_dir_all(&path)
            .with_context(|| format!("Failed to remove {}", path.display()))?;
    }
    tracing::info!("Meeting deleted: {dir}");
    Ok(())
}

/// The transcript as text, a line per [`Line`], labelled by its source
pub fn transcript(conn: &Connection, id: i64) -> Result<String> {
    let mut stmt = conn
        .prepare_cached("SELECT source, body FROM segment WHERE meeting = ?1 ORDER BY position")?;
    let lines = stmt.query_map([id], |r| {
        Ok(labelled(
            r.get::<_, Option<String>>(0)?.as_deref(),
            &r.get::<_, String>(1)?,
        ))
    })?;
    Ok(lines.collect::<rusqlite::Result<Vec<_>>>()?.join("\n"))
}

/// The AI analysis of a meeting, if there is one
pub fn analysis(conn: &Connection, id: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT analysis FROM meeting WHERE id = ?1", [id], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten())
}

/// Replace the transcript and mark the meeting transcribed. A meeting deleted
/// while the transcription ran is an error.
fn save_transcript(conn: &mut Connection, id: i64, lines: &[Line]) -> Result<()> {
    db::write(conn, |tx| {
        let changed = tx.execute(
            "UPDATE meeting SET status = 'transcribed', last_error = NULL WHERE id = ?1",
            [id],
        )?;
        if changed == 0 {
            bail!("The meeting no longer exists");
        }
        tx.execute("DELETE FROM segment WHERE meeting = ?1", [id])?;
        let mut insert = tx.prepare_cached(
            "INSERT INTO segment (meeting, position, start_secs, source, body) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (position, line) in lines.iter().enumerate() {
            insert.execute(params![
                id,
                position as i64,
                line.start_secs,
                line.source,
                line.text
            ])?;
        }
        Ok(())
    })
}

/// Save the analysis and mark the meeting analyzed. A meeting deleted while the
/// request ran is an error.
fn save_analysis(conn: &mut Connection, id: i64, analysis: &str) -> Result<()> {
    db::write(conn, |tx| {
        let changed = tx.execute(
            "UPDATE meeting SET analysis = ?2, status = 'analyzed', last_error = NULL WHERE id = ?1",
            params![id, analysis],
        )?;
        if changed == 0 {
            bail!("The meeting no longer exists");
        }
        Ok(())
    })
}

/// Find any audio file for playback (prefers OPUS, falls back to WAV)
pub fn find_playback_file(dir: &Path) -> Option<PathBuf> {
    [
        "mixed.opus",
        "mixed.wav",
        "system.opus",
        "system.wav",
        "mic.opus",
        "mic.wav",
    ]
    .iter()
    .map(|name| dir.join(name))
    .find(|p| p.exists())
}

/// Format duration as human-readable string
pub fn format_duration(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let secs = secs % 60;
    if hours > 0 {
        format!("{}h {:02}m {:02}s", hours, mins, secs)
    } else {
        format!("{}m {:02}s", mins, secs)
    }
}

/// A transcript line as shown, with its source when the meeting has several
pub fn labelled(source: Option<&str>, text: &str) -> String {
    match source {
        Some("mic") => format!("[Mic] {text}"),
        Some(_) => format!("[System] {text}"),
        None => text.to_string(),
    }
}

/// Analyze a meeting transcript using AI.
/// Call this from a blocking thread with its own connection.
pub fn analyze(
    conn: &mut Connection,
    id: i64,
    route: &crate::core::state::ChatRoute,
) -> Result<()> {
    use crate::core::api::LlmClient;
    use crate::core::state::{Message, Role};

    let transcript = transcript(conn, id)?;
    if transcript.is_empty() {
        bail!("The meeting has no transcript");
    }

    let system_prompt = "You analyze a transcript made by speech recognition. It can be a meeting, \
        a call, a talk, a lecture, an interview or a note spoken by one person. Expect recognition \
        errors: read unclear words by context and do not quote obvious mistakes. \
        Lines marked [Mic] are the user. Lines marked [System] are what their computer played: \
        other participants or a recording.\n\n\
        Write in the language of the transcript. Start with a short summary: what the recording is \
        and its main points. Then add only the sections the content supports:\n\
        - Decisions: what the participants agreed on.\n\
        - Action items: who does what, with the deadline if one was said.\n\
        - Open questions: what was left unresolved.\n\
        For a talk or a lecture, list its key ideas and facts instead.\n\
        Never invent decisions, tasks, names or dates that are not in the transcript. \
        Use markdown headings and lists.";

    let messages = vec![Message {
        role: Role::User,
        content: format!("Transcript:\n\n{transcript}"),
        image: None,
    }];

    let response = LlmClient::for_route(route).chat(&messages, system_prompt)?;
    save_analysis(conn, id, &response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_in(dir: &tempfile::TempDir) -> Connection {
        db::open(&dir.path().join("shaya.db")).unwrap()
    }

    fn added(conn: &mut Connection) -> Meeting {
        let mut meeting = Meeting::new(true);
        meeting.id = add(conn, db::PERSONAL, &meeting).unwrap();
        meeting
    }

    fn line(start_secs: f64, source: Option<&str>, text: &str) -> Line {
        Line {
            start_secs,
            source: source.map(str::to_string),
            text: text.to_string(),
        }
    }

    fn found(conn: &Connection, query: &str) -> Vec<(db::Kind, i64)> {
        let query = db::Query {
            words: query,
            kinds: &[db::Kind::Segment, db::Kind::Analysis],
            projects: &[db::PERSONAL],
            dates: None,
        };
        db::search(conn, &query, 80, 0..10)
            .unwrap()
            .into_iter()
            .map(|h| (h.kind, h.id))
            .collect()
    }

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, "audio").unwrap();
        path
    }

    #[test]
    fn startup_releases_interrupted_meetings_and_removes_audio_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let meeting = added(&mut conn);
        let base = dir.path().join("meetings");
        let kept = base.join(&meeting.dir);
        let orphan = base.join("meeting-0");
        fs::create_dir_all(&kept).unwrap();
        fs::create_dir_all(&orphan).unwrap();

        recover_in(&mut conn, &base).unwrap();

        let meeting = get(&conn, meeting.id).unwrap().unwrap();
        assert_eq!(meeting.status, MeetingStatus::Completed);
        assert!(meeting.last_error.is_some());
        assert!(kept.exists());
        assert!(!orphan.exists());
    }

    #[test]
    fn text_of_a_deleted_meeting_is_not_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let meeting = added(&mut conn);
        delete_in(&mut conn, meeting.id, dir.path()).unwrap();

        assert!(save_transcript(&mut conn, meeting.id, &[line(0.0, None, "lost")]).is_err());
        assert!(save_analysis(&mut conn, meeting.id, "lost").is_err());
        assert!(found(&conn, "lost").is_empty());
    }

    #[test]
    fn transcript_and_analysis_are_searchable_until_the_meeting_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let meeting = added(&mut conn);
        let audio = dir.path().join(&meeting.dir);
        fs::create_dir(&audio).unwrap();
        touch(&audio, "system.opus");

        let lines = [
            line(0.0, Some("system"), "Обсудили базу данных"),
            line(4.5, Some("mic"), "החלטנו על המסד"),
        ];
        save_transcript(&mut conn, meeting.id, &lines).unwrap();
        assert_eq!(
            transcript(&conn, meeting.id).unwrap(),
            "[System] Обсудили базу данных\n[Mic] החלטנו על המסד"
        );
        assert_eq!(found(&conn, "מסד")[0].0, db::Kind::Segment);

        save_analysis(&mut conn, meeting.id, "Decision: SQLite").unwrap();
        assert_eq!(
            analysis(&conn, meeting.id).unwrap().as_deref(),
            Some("Decision: SQLite")
        );
        assert_eq!(found(&conn, "sqlite"), [(db::Kind::Analysis, meeting.id)]);
        save_analysis(&mut conn, meeting.id, "Decision: files").unwrap();
        assert!(found(&conn, "sqlite").is_empty());
        let status = get(&conn, meeting.id).unwrap().unwrap().status;
        assert_eq!(status, MeetingStatus::Analyzed);

        delete_in(&mut conn, meeting.id, dir.path()).unwrap();
        assert!(found(&conn, "files").is_empty());
        assert!(found(&conn, "базу").is_empty());
        assert!(!audio.exists());
        assert!(get(&conn, meeting.id).unwrap().is_none());
    }
}
