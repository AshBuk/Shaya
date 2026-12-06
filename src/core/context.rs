// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! What an agent reads from Shaya and proposes to it: search over conversations,
//! meeting text, notes and memory, a source opened by its ID, sources listed by
//! date, and memory proposals. Replies are text for a model. Every operation
//! takes the projects it may see, and a source of another project is reported
//! like one that does not exist.

use crate::core::memory::{self, Entry, Proposed};
use crate::core::{db, meeting};
use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, Days, Local, NaiveDate, NaiveDateTime, TimeZone};
use rusqlite::{Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::Deserialize;
use std::fmt::{self, Write};
use std::ops::Range;
use std::str::FromStr;

/// Characters of text around the match in a search result
const SNIPPET_CHARS: usize = 240;

/// Neighbors on each side when a message is read by its ID
const MESSAGES_AROUND: usize = 2;

/// Neighbors on each side when a transcript line is read by its ID
const LINES_AROUND: usize = 10;

/// A kind of source, as a model names it in a filter
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Conversations,
    Meetings,
    Notes,
    Memory,
}

impl Source {
    /// `chosen` without repeats, every kind when it is empty
    fn pick(chosen: &[Self]) -> impl Iterator<Item = Self> {
        [
            Self::Conversations,
            Self::Meetings,
            Self::Notes,
            Self::Memory,
        ]
        .into_iter()
        .filter(move |s| chosen.is_empty() || chosen.contains(s))
    }

    fn kinds(self) -> &'static [db::Kind] {
        match self {
            Self::Conversations => &[db::Kind::Conversation, db::Kind::Message],
            Self::Meetings => &[db::Kind::Meeting, db::Kind::Segment, db::Kind::Analysis],
            Self::Notes => &[db::Kind::Note],
            Self::Memory => &[db::Kind::Memory],
        }
    }
}

/// What a model reads by ID, written `kind:id`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ref {
    Conversation(i64),
    Message(i64),
    Meeting(i64),
    /// A line of a meeting transcript
    Segment(i64),
    Note(i64),
    Memory(i64),
}

impl fmt::Display for Ref {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, id) = match *self {
            Self::Conversation(id) => ("conversation", id),
            Self::Message(id) => ("message", id),
            Self::Meeting(id) => ("meeting", id),
            Self::Segment(id) => ("segment", id),
            Self::Note(id) => ("note", id),
            Self::Memory(id) => ("memory", id),
        };
        write!(f, "{kind}:{id}")
    }
}

impl FromStr for Ref {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let invalid = || {
            anyhow!(
                "{text:?} is not an ID. IDs look like conversation:3, message:12, meeting:2, segment:40, note:5 or memory:4."
            )
        };
        let (kind, id) = text.trim().split_once(':').ok_or_else(invalid)?;
        let id = id.parse().map_err(|_| invalid())?;
        Ok(match kind {
            "conversation" => Self::Conversation(id),
            "message" => Self::Message(id),
            "meeting" => Self::Meeting(id),
            "segment" => Self::Segment(id),
            "note" => Self::Note(id),
            "memory" => Self::Memory(id),
            _ => return Err(invalid()),
        })
    }
}

/// The range between two times a model gave, see [`parse_time`]
pub fn dates(since: Option<&str>, until: Option<&str>) -> Result<Option<Range<i64>>> {
    if since.is_none() && until.is_none() {
        return Ok(None);
    }
    let start = since.map(|t| parse_time(t, false)).transpose()?;
    let end = until.map(|t| parse_time(t, true)).transpose()?;
    let range = start.unwrap_or(i64::MIN)..end.unwrap_or(i64::MAX);
    if range.is_empty() {
        bail!("`since` must be before `until`.");
    }
    Ok(Some(range))
}

/// Unix milliseconds of an RFC 3339 time or a local date with or without a time.
/// A date alone stands for its start, or with `end` for the start of the next
/// day, so a range ending on a date includes that day.
fn parse_time(text: &str, end: bool) -> Result<i64> {
    let text = text.trim();
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Ok(time.timestamp_millis());
    }
    let naive = ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
        .or_else(|| {
            let day = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
            let day = if end {
                day.checked_add_days(Days::new(1))?
            } else {
                day
            };
            day.and_hms_opt(0, 0, 0)
        });
    naive
        .and_then(|t| Local.from_local_datetime(&t).earliest())
        .map(|t| t.timestamp_millis())
        .ok_or_else(|| {
            anyhow!("Cannot read the time {text:?}. Use 2026-11-30, 2026-11-30T14:00 or RFC 3339.")
        })
}

/// Search results at `ranks`, best first, each with the ID of its source
pub fn search(
    conn: &Connection,
    projects: &[i64],
    words: &str,
    sources: &[Source],
    dates: Option<Range<i64>>,
    ranks: Range<usize>,
) -> Result<String> {
    if words.trim().is_empty() {
        bail!("The query is empty. Give words that occur in the text you look for.");
    }
    let kinds: Vec<db::Kind> = Source::pick(sources)
        .flat_map(|s| s.kinds().iter().copied())
        .collect();
    let query = db::Query {
        words,
        kinds: &kinds,
        projects,
        dates,
    };
    let (offset, limit) = (ranks.start, ranks.len());
    // One more than asked tells whether there are more.
    let mut hits = db::search(conn, &query, SNIPPET_CHARS, offset..ranks.end + 1)?;
    let more = hits.len() > limit;
    hits.truncate(limit);
    let mut out = String::new();
    for hit in hits {
        if let Some(origin) = origin(conn, &hit)? {
            let snippet = hit
                .snippet
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .replace(db::MARK.0, "**")
                .replace(db::MARK.1, "**");
            writeln!(out, "{origin}\n{snippet}\n")?;
        }
    }
    if out.is_empty() && offset > 0 {
        return Ok(format!("No more results for {words:?}."));
    }
    if out.is_empty() {
        return Ok(format!(
            "Nothing found for {words:?}. Every word must occur in the text: try fewer words or a word stem."
        ));
    }
    if more {
        let next = ranks.end;
        writeln!(out, "[More results: search again with offset {next}.]")?;
    }
    Ok(out.trim_end().to_owned())
}

/// The line that names where a hit comes from, `None` when it was deleted
/// after the search
fn origin(conn: &Connection, hit: &db::Hit) -> Result<Option<String>> {
    let id = hit.id;
    let row = match hit.kind {
        db::Kind::Memory => {
            return Ok(memory::get(conn, id)?.map(|e| format!("[memory:{id}] {}", summary(&e))));
        }
        db::Kind::Message => conn
            .prepare_cached(
                "SELECT c.id, c.title, c.created_at, m.role
                 FROM message m JOIN conversation c ON c.id = m.conversation WHERE m.id = ?1",
            )?
            .query_row([id], |r| {
                Ok(format!(
                    "[message:{id}] {} in conversation:{} {:?} · {}",
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    time(r.get(2)?)
                ))
            }),
        db::Kind::Note => conn
            .prepare_cached("SELECT title, updated_at FROM note WHERE id = ?1")?
            .query_row([id], |r| {
                Ok(format!(
                    "[note:{id}] {:?} · {}",
                    r.get::<_, String>(0)?,
                    time(r.get(1)?)
                ))
            }),
        db::Kind::Segment => conn
            .prepare_cached(
                "SELECT mt.id, mt.title, mt.started_at, s.start_secs
                 FROM segment s JOIN meeting mt ON mt.id = s.meeting WHERE s.id = ?1",
            )?
            .query_row([id], |r| {
                Ok(format!(
                    "[segment:{id}] at {} in meeting:{} {:?} · {}",
                    timecode(r.get(3)?),
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    time(r.get(2)?)
                ))
            }),
        db::Kind::Conversation => conn
            .prepare_cached(
                "SELECT created_at, (SELECT count(*) FROM message WHERE conversation = ?1)
                 FROM conversation WHERE id = ?1",
            )?
            .query_row([id], |r| {
                Ok(format!(
                    "[conversation:{id}] title · {} · {} messages",
                    time(r.get(0)?),
                    r.get::<_, i64>(1)?
                ))
            }),
        db::Kind::Meeting => conn
            .prepare_cached("SELECT started_at, duration_secs FROM meeting WHERE id = ?1")?
            .query_row([id], |r| {
                Ok(format!(
                    "[meeting:{id}] title · {} · {}",
                    time(r.get(0)?),
                    meeting::format_duration(r.get::<_, i64>(1)? as u64)
                ))
            }),
        db::Kind::Analysis => conn
            .prepare_cached("SELECT title, started_at FROM meeting WHERE id = ?1")?
            .query_row([id], |r| {
                Ok(format!(
                    "[meeting:{id}] analysis of {:?} · {}",
                    r.get::<_, String>(0)?,
                    time(r.get(1)?)
                ))
            }),
    };
    Ok(row.optional()?)
}

/// A source with its header. Text longer than `max_chars` comes in pages from
/// character `offset`. A message or a transcript line comes with `around`
/// neighbors on each side.
pub fn read(
    conn: &Connection,
    projects: &[i64],
    source: Ref,
    around: Option<usize>,
    offset: usize,
    max_chars: usize,
) -> Result<String> {
    let missing = || anyhow!("{source} does not exist. Search again for current IDs.");
    let visible = |project: i64| projects.contains(&project);
    let neighbors = |position: i64, default| {
        let n = around.unwrap_or(default) as i64;
        position - n..position + n + 1
    };

    let (header, body) = match source {
        Ref::Conversation(id) => {
            let header = conversation(conn, id)?
                .filter(|(project, _)| visible(*project))
                .ok_or_else(missing)?
                .1;
            (header, messages(conn, id, 0..i64::MAX, None)?)
        }
        Ref::Message(id) => {
            let (chat, position): (i64, i64) = conn
                .query_row(
                    "SELECT conversation, position FROM message WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or_else(missing)?;
            let header = conversation(conn, chat)?
                .filter(|(project, _)| visible(*project))
                .ok_or_else(missing)?
                .1;
            let body = messages(conn, chat, neighbors(position, MESSAGES_AROUND), Some(id))?;
            (
                format!("{header}\nAround {source}; read conversation:{chat} for all of it."),
                body,
            )
        }
        Ref::Meeting(id) => {
            let (header, analysis) = meeting(conn, id)?
                .filter(|(project, ..)| visible(*project))
                .map(|(_, header, analysis)| (header, analysis))
                .ok_or_else(missing)?;
            let lines = lines(conn, id, 0..i64::MAX, None)?;
            let mut body = analysis.map_or_else(String::new, |a| format!("Analysis:\n{a}\n\n"));
            if lines.is_empty() {
                body.push_str("No transcript yet.");
            } else {
                write!(body, "Transcript:\n{lines}")?;
            }
            (header, body)
        }
        Ref::Segment(id) => {
            let (id_meeting, position): (i64, i64) = conn
                .query_row(
                    "SELECT meeting, position FROM segment WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or_else(missing)?;
            let header = meeting(conn, id_meeting)?
                .filter(|(project, ..)| visible(*project))
                .ok_or_else(missing)?
                .1;
            let body = lines(
                conn,
                id_meeting,
                neighbors(position, LINES_AROUND),
                Some(id),
            )?;
            (
                format!("{header}\nAround {source}; read meeting:{id_meeting} for all of it."),
                body,
            )
        }
        Ref::Memory(id) => {
            let entry = memory::get(conn, id)?
                .filter(|e| visible(e.project))
                .ok_or_else(missing)?;
            let mut header = format!("{source} {}", summary(&entry));
            if let Some(origin) = &entry.source {
                write!(header, " · source {origin}")?;
            }
            (header, entry.body)
        }
        Ref::Note(id) => conn
            .query_row(
                "SELECT project, title, updated_at, body FROM note WHERE id = ?1",
                [id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        format!(
                            "{source} {:?} · changed {}",
                            r.get::<_, String>(1)?,
                            time(r.get(2)?)
                        ),
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
            .filter(|(project, ..)| visible(*project))
            .map(|(_, header, body)| (header, body))
            .ok_or_else(missing)?,
    };
    Ok(format!("{header}\n\n{}", page(&body, offset, max_chars)?))
}

/// Kind, status, revision, author and date of a memory entry, for a model
fn summary(entry: &Entry) -> String {
    let changed = time(entry.updated_at);
    let kind = entry.kind.as_str();
    match entry.replaces {
        _ if entry.confirmed => {
            let author = match entry.author.as_str() {
                memory::USER => "the user",
                agent => agent,
            };
            format!(
                "{kind} · confirmed · revision {} by {author} · {changed}",
                entry.revision
            )
        }
        Some((target, revision)) => format!(
            "{kind} · proposed by {} as a change to memory:{target} at revision {revision} · {changed}",
            entry.author
        ),
        None => format!("{kind} · proposed by {} · {changed}", entry.author),
    }
}

/// The project of a source, `None` when it does not exist
pub fn project_of(conn: &Connection, source: Ref) -> Result<Option<i64>> {
    let (sql, id) = match source {
        Ref::Conversation(id) => ("SELECT project FROM conversation WHERE id = ?1", id),
        Ref::Message(id) => (
            "SELECT c.project FROM message m JOIN conversation c ON c.id = m.conversation
             WHERE m.id = ?1",
            id,
        ),
        Ref::Meeting(id) => ("SELECT project FROM meeting WHERE id = ?1", id),
        Ref::Segment(id) => (
            "SELECT mt.project FROM segment s JOIN meeting mt ON mt.id = s.meeting
             WHERE s.id = ?1",
            id,
        ),
        Ref::Note(id) => ("SELECT project FROM note WHERE id = ?1", id),
        Ref::Memory(id) => ("SELECT project FROM memory WHERE id = ?1", id),
    };
    Ok(conn
        .prepare_cached(sql)?
        .query_row([id], |r| r.get(0))
        .optional()?)
}

/// A memory entry as an agent proposes it
#[derive(Deserialize, JsonSchema)]
pub struct Proposal {
    /// One self-contained statement in the user's language, such as "We store all text in
    /// SQLite; audio stays in files." At most 2000 characters.
    pub text: String,
    pub kind: memory::Kind,
    /// The ID of the source it rests on, from context_search or context_read, such as segment:40.
    pub source: Option<String>,
    /// To change a confirmed entry: its ID, such as memory:4.
    pub replaces: Option<String>,
    /// With replaces: the revision of the entry you read.
    pub revision: Option<u32>,
}

/// Record a proposal by `author`. It goes to the project of the entry it
/// changes, or of its source, or else to the first of `projects`.
pub fn propose(
    conn: &mut Connection,
    projects: &[i64],
    author: &str,
    proposal: Proposal,
) -> Result<String> {
    let missing = |source: Ref| anyhow!("{source} does not exist. Search again for current IDs.");
    let source = proposal.source.as_deref().map(str::parse).transpose()?;
    let source_project = match source {
        Some(source) => Some(
            project_of(conn, source)?
                .filter(|p| projects.contains(p))
                .ok_or_else(|| missing(source))?,
        ),
        None => None,
    };
    let replaces = match (proposal.replaces.as_deref(), proposal.revision) {
        (None, _) => None,
        (Some(_), None) => bail!("Give the revision of the entry you read with `replaces`."),
        (Some(id), Some(_)) => {
            let Ref::Memory(id) = id.parse()? else {
                bail!("`replaces` takes a memory ID, such as memory:4.");
            };
            let target = memory::get(conn, id)?
                .filter(|e| projects.contains(&e.project))
                .ok_or_else(|| missing(Ref::Memory(id)))?;
            if !target.confirmed {
                bail!("memory:{id} is itself a proposal; only a confirmed entry can be changed.");
            }
            Some(target)
        }
    };
    let project = replaces
        .as_ref()
        .map(|e| e.project)
        .or(source_project)
        .or(projects.first().copied())
        .ok_or_else(|| anyhow!("No project is open to this connection."))?;
    let proposed = memory::propose(
        conn,
        &memory::Proposal {
            project,
            kind: proposal.kind,
            body: &proposal.text,
            source: source.map(|s| s.to_string()),
            replaces: replaces
                .zip(proposal.revision)
                .map(|(e, r)| (e.id, r.into())),
            author,
        },
    )?;
    Ok(match proposed {
        Proposed::New(id) => format!(
            "Proposed as memory:{id}. The user confirms, edits or rejects it in Shaya; \
             until then search shows it as proposed."
        ),
        Proposed::Same(e) if e.confirmed => {
            format!("memory:{} already says this and is confirmed.", e.id)
        }
        Proposed::Same(e) => format!(
            "memory:{} already proposes this and waits for the user.",
            e.id
        ),
    })
}

/// The project and header line of a conversation
fn conversation(conn: &Connection, id: i64) -> Result<Option<(i64, String)>> {
    Ok(conn
        .query_row(
            "SELECT project, title, created_at, (SELECT count(*) FROM message WHERE conversation = ?1)
             FROM conversation WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    format!(
                        "conversation:{id} {:?} · {} · {} messages",
                        r.get::<_, String>(1)?,
                        time(r.get(2)?),
                        r.get::<_, i64>(3)?
                    ),
                ))
            },
        )
        .optional()?)
}

/// Messages of a conversation at `positions`, `target` marked with an arrow
fn messages(
    conn: &Connection,
    conversation: i64,
    positions: Range<i64>,
    target: Option<i64>,
) -> Result<String> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, role, body FROM message
         WHERE conversation = ?1 AND position >= ?2 AND position < ?3 ORDER BY position",
    )?;
    let rows = stmt.query_map([conversation, positions.start, positions.end], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = String::new();
    for row in rows {
        let (id, role, body) = row?;
        let arrow = if target == Some(id) { "→ " } else { "" };
        writeln!(out, "{arrow}[message:{id}] {role}:\n{body}\n")?;
    }
    Ok(out.trim_end().to_owned())
}

/// The project, header line and analysis of a meeting
fn meeting(conn: &Connection, id: i64) -> Result<Option<(i64, String, Option<String>)>> {
    Ok(conn
        .query_row(
            "SELECT project, title, started_at, duration_secs, status, analysis
             FROM meeting WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    format!(
                        "meeting:{id} {:?} · {} · {} · {}",
                        r.get::<_, String>(1)?,
                        time(r.get(2)?),
                        meeting::format_duration(r.get::<_, i64>(3)? as u64),
                        r.get::<_, String>(4)?
                    ),
                    r.get(5)?,
                ))
            },
        )
        .optional()?)
}

/// Transcript lines of a meeting at `positions`, `target` marked with an arrow
fn lines(
    conn: &Connection,
    meeting: i64,
    positions: Range<i64>,
    target: Option<i64>,
) -> Result<String> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, start_secs, source, body FROM segment
         WHERE meeting = ?1 AND position >= ?2 AND position < ?3 ORDER BY position",
    )?;
    let rows = stmt.query_map([meeting, positions.start, positions.end], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, f64>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut out = String::new();
    for row in rows {
        let (id, start, source, body) = row?;
        let arrow = if target == Some(id) { "→ " } else { "" };
        let line = meeting::labelled(source.as_deref(), &body);
        writeln!(out, "{arrow}{} {line}", timecode(start))?;
    }
    Ok(out.trim_end().to_owned())
}

/// Up to `max` characters of `text` from character `offset`, ended at a line
/// break when one is in the second half, with where to read on
fn page(text: &str, offset: usize, max: usize) -> Result<String> {
    let total = text.chars().count();
    if offset > 0 && offset >= total {
        bail!("The offset {offset} is past the end: the text has {total} characters.");
    }
    let rest: String = text.chars().skip(offset).take(max).collect();
    if offset + rest.chars().count() >= total {
        return Ok(rest);
    }
    let part = match rest.rfind('\n') {
        Some(cut) if cut > rest.len() / 2 => &rest[..cut],
        _ => &rest,
    };
    let next = offset + part.chars().count();
    Ok(format!(
        "{part}\n\n[Characters {offset} to {next} of {total}. Read on with offset {next}.]"
    ))
}

/// Sources newest first, with their IDs
pub fn list(
    conn: &Connection,
    projects: &[i64],
    sources: &[Source],
    dates: Option<Range<i64>>,
    limit: usize,
) -> Result<String> {
    // Project IDs come from Shaya, not from the model, so they are written inline.
    let in_projects = projects
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let parts: Vec<String> = Source::pick(sources)
        .map(|source| match source {
            Source::Conversations => format!(
                "SELECT 'conversation', id, title, created_at,
                        (SELECT count(*) FROM message WHERE conversation = c.id), NULL
                 FROM conversation c
                 WHERE project IN ({in_projects}) AND created_at BETWEEN ?1 AND ?2"
            ),
            Source::Meetings => format!(
                "SELECT 'meeting', id, title, started_at, duration_secs, status FROM meeting
                 WHERE project IN ({in_projects}) AND started_at BETWEEN ?1 AND ?2"
            ),
            Source::Notes => format!(
                "SELECT 'note', id, title, updated_at, length(body), NULL FROM note
                 WHERE project IN ({in_projects}) AND updated_at BETWEEN ?1 AND ?2"
            ),
            Source::Memory => format!(
                "SELECT 'memory', id, substr(body, 1, 80), updated_at, revision,
                        iif(confirmed, 'confirmed', 'proposed') FROM memory
                 WHERE project IN ({in_projects}) AND updated_at BETWEEN ?1 AND ?2"
            ),
        })
        .collect();
    let sql = format!("{} ORDER BY 4 DESC LIMIT ?3", parts.join(" UNION ALL "));
    let dates = dates.unwrap_or(i64::MIN..i64::MAX);

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([dates.start, dates.end - 1, limit as i64], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut out = String::new();
    for row in rows {
        let (kind, id, title, at, size, status) = row?;
        let size = match kind.as_str() {
            "conversation" => format!("{size} messages"),
            "meeting" => format!(
                "{}, {}",
                meeting::format_duration(size as u64),
                status.unwrap_or_default()
            ),
            "memory" => format!("{}, revision {size}", status.unwrap_or_default()),
            _ => format!("{size} characters"),
        };
        writeln!(out, "{kind}:{id} · {} · {title:?} · {size}", time(at))?;
    }
    if out.is_empty() {
        return Ok("Nothing in this range.".to_owned());
    }
    Ok(out.trim_end().to_owned())
}

/// Unix milliseconds as local time to the minute
fn time(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).map_or_else(String::new, |t| {
        t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string()
    })
}

/// Seconds from the start of a meeting as `m:ss` or `h:mm:ss`
fn timecode(secs: f64) -> String {
    let secs = secs as u64;
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    const WORK: i64 = 2;

    fn db_in(dir: &tempfile::TempDir) -> Connection {
        let mut conn = db::open(&dir.path().join("shaya.db")).unwrap();
        db::write(&mut conn, |tx| {
            tx.execute("INSERT INTO project (id, name) VALUES (?1, 'Work')", [WORK])?;
            Ok(())
        })
        .unwrap();
        conn
    }

    /// A conversation in `project` and the IDs of its messages
    fn conversation(conn: &mut Connection, project: i64, bodies: &[&str]) -> (i64, Vec<i64>) {
        db::write(conn, |tx| {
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

    #[test]
    fn another_project_is_not_found_listed_or_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let (chat, messages) = conversation(&mut conn, WORK, &["the secret plan"]);
        let personal = [db::PERSONAL];

        for words in ["secret", "chat"] {
            let found = search(&conn, &personal, words, &[], None, 0..10).unwrap();
            assert!(found.starts_with("Nothing found"), "{found}");
        }
        assert_eq!(
            list(&conn, &personal, &[], None, 10).unwrap(),
            "Nothing in this range."
        );
        for source in [Ref::Conversation(chat), Ref::Message(messages[0])] {
            let error = read(&conn, &personal, source, None, 0, 1000).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{source} does not exist. Search again for current IDs.")
            );
        }

        let found = search(&conn, &[WORK], "secret", &[], None, 0..10).unwrap();
        assert!(
            found.contains(&format!("[message:{}]", messages[0])),
            "{found}"
        );
        assert!(found.contains("the **secret** plan"), "{found}");
        let found = search(&conn, &[WORK], "chat", &[], None, 0..10).unwrap();
        assert!(
            found.contains(&format!("[conversation:{chat}] title")),
            "{found}"
        );
    }

    fn proposal(text: &str, source: Option<&str>) -> Proposal {
        Proposal {
            text: text.to_owned(),
            kind: memory::Kind::Decision,
            source: source.map(str::to_owned),
            replaces: None,
            revision: None,
        }
    }

    #[test]
    fn a_proposal_is_found_after_confirmed_memory_with_its_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let (_, messages) = conversation(&mut conn, WORK, &["storage talk"]);
        let both = [db::PERSONAL, WORK];
        let source = format!("message:{}", messages[0]);

        let reply = propose(
            &mut conn,
            &both,
            "agent",
            proposal("storage: SQLite", Some(&source)),
        );
        assert!(reply.unwrap().starts_with("Proposed as memory:1."));
        propose(&mut conn, &both, "agent", proposal("storage: files", None)).unwrap();
        memory::accept(&mut conn, 2, memory::Kind::Decision, "storage: files").unwrap();

        let found = search(&conn, &[WORK], "storage", &[Source::Memory], None, 0..10).unwrap();
        assert!(
            found.starts_with("[memory:1] decision · proposed by agent"),
            "{found}"
        );
        let found = search(&conn, &both, "storage", &[Source::Memory], None, 0..10).unwrap();
        assert!(
            found.starts_with("[memory:2] decision · confirmed · revision 1 by agent"),
            "{found}"
        );
        memory::edit(
            &mut conn,
            2,
            memory::Kind::Decision,
            "storage: SQLite files",
        )
        .unwrap();
        let edited = read(&conn, &both, Ref::Memory(2), None, 0, 1000).unwrap();
        assert!(
            edited.starts_with("memory:2 decision · confirmed · revision 2 by the user"),
            "{edited}"
        );

        let read_back = read(&conn, &[WORK], Ref::Memory(1), None, 0, 1000).unwrap();
        assert!(
            read_back.contains(&format!("source {source}")),
            "{read_back}"
        );
        let error = propose(
            &mut conn,
            &[db::PERSONAL],
            "agent",
            proposal("x", Some(&source)),
        );
        assert_eq!(
            error.unwrap_err().to_string(),
            format!("{source} does not exist. Search again for current IDs.")
        );
    }

    #[test]
    fn search_results_come_in_pages() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        for _ in 0..3 {
            conversation(&mut conn, db::PERSONAL, &["release"]);
        }
        let page = |offset| {
            search(
                &conn,
                &[db::PERSONAL],
                "release",
                &[],
                None,
                offset..offset + 2,
            )
            .unwrap()
        };

        let first = page(0);
        assert_eq!(first.matches("[message:").count(), 2, "{first}");
        assert!(first.ends_with("[More results: search again with offset 2.]"));
        let last = page(2);
        assert_eq!(last.matches("[message:").count(), 1, "{last}");
        assert!(!last.contains("More results"));
        assert_eq!(page(3), "No more results for \"release\".");
    }

    #[test]
    fn a_message_is_read_with_its_neighbors() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let bodies = ["one", "two", "three", "four", "five", "six"];
        let (chat, messages) = conversation(&mut conn, db::PERSONAL, &bodies);

        let text = read(
            &conn,
            &[db::PERSONAL],
            Ref::Message(messages[3]),
            Some(1),
            0,
            1000,
        )
        .unwrap();
        assert!(text.contains(&format!("read conversation:{chat} for all of it")));
        assert!(text.contains(&format!("→ [message:{}] user:\nfour", messages[3])));
        for (i, id) in messages.iter().enumerate() {
            let shown = text.contains(&format!("[message:{id}]"));
            assert_eq!(shown, (2..=4).contains(&i), "{}", bodies[i]);
        }
    }

    #[test]
    fn a_long_source_is_read_in_pages() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let body = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let id = crate::core::notes::add(&mut conn, db::PERSONAL, "long", &body).unwrap();
        let note = Ref::Note(id);

        let mut read_back = String::new();
        let mut offset = 0;
        loop {
            let text = read(&conn, &[db::PERSONAL], note, None, offset, 200).unwrap();
            let page = text.split_once("\n\n").unwrap().1;
            match page.rsplit_once("Read on with offset ") {
                Some((part, next)) => {
                    read_back.push_str(part.rsplit_once("\n\n[").unwrap().0);
                    offset = next.trim_end_matches(".]").parse().unwrap();
                }
                None => {
                    read_back.push_str(page);
                    break;
                }
            }
        }
        assert_eq!(read_back, body);
    }
}
