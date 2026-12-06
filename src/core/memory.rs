// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Memory: short entries an agent proposes and only the user confirms.
//!
//! A change to a confirmed entry is proposed against the revision the agent
//! read. Accepting it keeps the earlier text as a revision, so an entry keeps
//! its ID across changes. A rejected proposal is deleted.

use crate::core::db;
use anyhow::{Result, bail};
use chrono::Utc;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use schemars::JsonSchema;
use serde::Deserialize;

/// Longest entry, in characters
pub const MAX_CHARS: usize = 2000;

/// The author of a change made in Shaya itself
pub const USER: &str = "user";

/// What an entry records
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Decision,
    Preference,
    Fact,
    OpenQuestion,
}

impl Kind {
    pub const ALL: [Self; 4] = [
        Self::Decision,
        Self::Preference,
        Self::Fact,
        Self::OpenQuestion,
    ];

    /// As stored and as a model writes it
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Preference => "preference",
            Self::Fact => "fact",
            Self::OpenQuestion => "open_question",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Decision => "Decision",
            Self::Preference => "Preference",
            Self::Fact => "Fact",
            Self::OpenQuestion => "Open question",
        }
    }
}

impl FromSql for Kind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == text)
            .ok_or(FromSqlError::InvalidType)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: i64,
    pub project: i64,
    pub kind: Kind,
    pub body: String,
    /// False while the entry waits for the user
    pub confirmed: bool,
    pub revision: i64,
    /// The source it rests on, such as `meeting:2`
    pub source: Option<String>,
    /// [`USER`] or the MCP client that wrote the current text
    pub author: String,
    /// For a proposed change: the entry and the revision it was proposed against
    pub replaces: Option<(i64, i64)>,
    pub updated_at: i64,
}

/// An earlier text of an entry
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub revision: i64,
    pub kind: Kind,
    pub body: String,
    pub author: String,
    pub changed_at: i64,
}

/// A new entry or a change, as an agent sends it
pub struct Proposal<'a> {
    pub project: i64,
    pub kind: Kind,
    pub body: &'a str,
    pub source: Option<String>,
    /// The entry to change and the revision the agent read
    pub replaces: Option<(i64, i64)>,
    pub author: &'a str,
}

pub enum Proposed {
    New(i64),
    /// An entry of the project already has this text
    Same(Entry),
}

const COLUMNS: &str = "id, project, kind, body, confirmed, revision, source, author, \
                       replaces, base_revision, updated_at";

fn entry(r: &Row) -> rusqlite::Result<Entry> {
    let replaces: Option<i64> = r.get(8)?;
    Ok(Entry {
        id: r.get(0)?,
        project: r.get(1)?,
        kind: r.get(2)?,
        body: r.get(3)?,
        confirmed: r.get(4)?,
        revision: r.get(5)?,
        source: r.get(6)?,
        author: r.get(7)?,
        replaces: replaces.zip(r.get::<_, Option<i64>>(9)?),
        updated_at: r.get(10)?,
    })
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<Entry>> {
    let sql = format!("SELECT {COLUMNS} FROM memory WHERE id = ?1");
    Ok(conn
        .prepare_cached(&sql)?
        .query_row([id], entry)
        .optional()?)
}

/// The entries of `project`: proposals first, then confirmed ones, each newest first
pub fn list(conn: &Connection, project: i64) -> Result<Vec<Entry>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM memory WHERE project = ?1
         ORDER BY confirmed, updated_at DESC, id DESC"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map([project], entry)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Earlier texts of an entry, newest first
pub fn revisions(conn: &Connection, id: i64) -> Result<Vec<Revision>> {
    let mut stmt = conn.prepare_cached(
        "SELECT revision, kind, body, author, changed_at FROM memory_revision
         WHERE memory = ?1 ORDER BY revision DESC",
    )?;
    let rows = stmt.query_map([id], |r| {
        Ok(Revision {
            revision: r.get(0)?,
            kind: r.get(1)?,
            body: r.get(2)?,
            author: r.get(3)?,
            changed_at: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Record a proposal. Text the project already holds gives the entry that has
/// it, so a proposal repeated after a lost reply is one entry. A change to an
/// entry that moved past the revision the agent read is refused with its text.
pub fn propose(conn: &mut Connection, proposal: &Proposal) -> Result<Proposed> {
    let body = valid(proposal.body)?;
    db::write(conn, |tx| {
        let sql = format!("SELECT {COLUMNS} FROM memory WHERE project = ?1 AND body = ?2");
        let same = tx
            .query_row(&sql, params![proposal.project, body], entry)
            .optional()?;
        if let Some(same) = same {
            return Ok(Proposed::Same(same));
        }
        if let Some((id, read)) = proposal.replaces {
            let Some((revision, current)) = tx
                .query_row(
                    "SELECT revision, body FROM memory WHERE id = ?1",
                    [id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?
            else {
                bail!("memory:{id} does not exist. Search again for current IDs.");
            };
            if revision != read {
                bail!(
                    "memory:{id} is at revision {revision} now, not {read}. Its text now:\n{current}\n\
                     Propose again with revision {revision} if the change still applies."
                );
            }
        }
        let (replaces, base) = proposal.replaces.unzip();
        tx.execute(
            "INSERT INTO memory (project, kind, body, source, author, replaces, base_revision,
                                 created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![
                proposal.project,
                proposal.kind.as_str(),
                body,
                proposal.source,
                proposal.author,
                replaces,
                base,
                Utc::now().timestamp_millis()
            ],
        )?;
        Ok(Proposed::New(tx.last_insert_rowid()))
    })
}

/// Confirm a proposal with the text the user settled on. A proposed change goes
/// into the entry it replaces as its next revision and the proposal is removed.
pub fn accept(conn: &mut Connection, id: i64, kind: Kind, body: &str) -> Result<()> {
    let body = valid(body)?;
    db::write(conn, |tx| {
        let Some(proposal) = get(tx, id)?.filter(|e| !e.confirmed) else {
            bail!("The proposal no longer exists");
        };
        match proposal.replaces {
            None => {
                tx.execute(
                    "UPDATE memory SET kind = ?2, body = ?3, confirmed = 1, updated_at = ?4
                     WHERE id = ?1",
                    params![id, kind.as_str(), body, Utc::now().timestamp_millis()],
                )?;
            }
            Some((target, _)) => {
                let Some(target) = get(tx, target)? else {
                    bail!("The entry this proposal changes no longer exists");
                };
                let source = proposal.source.or(target.source.clone());
                revise(tx, &target, kind, body, &proposal.author, source)?;
                tx.execute("DELETE FROM memory WHERE id = ?1", [id])?;
            }
        }
        Ok(())
    })
}

/// The user's own change to a confirmed entry
pub fn edit(conn: &mut Connection, id: i64, kind: Kind, body: &str) -> Result<()> {
    let body = valid(body)?;
    db::write(conn, |tx| {
        let Some(current) = get(tx, id)?.filter(|e| e.confirmed) else {
            bail!("The entry no longer exists");
        };
        if current.kind != kind || current.body != body {
            let source = current.source.clone();
            revise(tx, &current, kind, body, USER, source)?;
        }
        Ok(())
    })
}

/// Keep the current text of `entry` as a revision and replace it
fn revise(
    tx: &Transaction,
    entry: &Entry,
    kind: Kind,
    body: &str,
    author: &str,
    source: Option<String>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO memory_revision (memory, revision, kind, body, author, changed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            entry.id,
            entry.revision,
            entry.kind.as_str(),
            entry.body,
            entry.author,
            entry.updated_at
        ],
    )?;
    tx.execute(
        "UPDATE memory SET kind = ?2, body = ?3, author = ?4, source = ?5,
                           revision = revision + 1, updated_at = ?6
         WHERE id = ?1",
        params![
            entry.id,
            kind.as_str(),
            body,
            author,
            source,
            Utc::now().timestamp_millis()
        ],
    )?;
    Ok(())
}

/// Delete an entry or a proposal, with its revisions and the changes proposed
/// to it. An unknown ID is no error.
pub fn delete(conn: &mut Connection, id: i64) -> Result<()> {
    db::write(conn, |tx| {
        tx.execute("DELETE FROM memory WHERE id = ?1", [id])?;
        Ok(())
    })
}

fn valid(body: &str) -> Result<&str> {
    let body = body.trim();
    if body.is_empty() {
        bail!("The entry is empty.");
    }
    let chars = body.chars().count();
    if chars > MAX_CHARS {
        bail!("The entry has {chars} characters; keep it to one statement of at most {MAX_CHARS}.");
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_in(dir: &tempfile::TempDir) -> Connection {
        db::open(&dir.path().join("shaya.db")).unwrap()
    }

    fn new(body: &str) -> Proposal<'_> {
        Proposal {
            project: db::PERSONAL,
            kind: Kind::Decision,
            body,
            source: None,
            replaces: None,
            author: "agent",
        }
    }

    fn propose_new(conn: &mut Connection, proposal: &Proposal) -> i64 {
        match propose(conn, proposal).unwrap() {
            Proposed::New(id) => id,
            Proposed::Same(e) => panic!("memory:{} already has it", e.id),
        }
    }

    #[test]
    fn a_repeated_proposal_is_one_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let id = propose_new(&mut conn, &new("Store text in SQLite"));
        let repeated = propose(&mut conn, &new(" Store text in SQLite ")).unwrap();
        assert!(matches!(repeated, Proposed::Same(e) if e.id == id && !e.confirmed));

        accept(&mut conn, id, Kind::Decision, "Store text in SQLite").unwrap();
        let repeated = propose(&mut conn, &new("Store text in SQLite")).unwrap();
        assert!(matches!(repeated, Proposed::Same(e) if e.id == id && e.confirmed));
        assert_eq!(list(&conn, db::PERSONAL).unwrap().len(), 1);
    }

    #[test]
    fn a_change_applies_to_the_revision_it_was_read_at() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let id = propose_new(&mut conn, &new("Use FTS5"));
        accept(&mut conn, id, Kind::Decision, "Use FTS5").unwrap();
        edit(&mut conn, id, Kind::Decision, "Use FTS5 with trigram").unwrap();

        let stale = Proposal {
            replaces: Some((id, 1)),
            ..new("Use vectors")
        };
        let error = propose(&mut conn, &stale).err().unwrap().to_string();
        assert!(
            error.contains("revision 2 now") && error.contains("with trigram"),
            "{error}"
        );

        let change = propose_new(
            &mut conn,
            &Proposal {
                replaces: Some((id, 2)),
                ..new("Use FTS5 and vectors")
            },
        );
        accept(&mut conn, change, Kind::Decision, "Use FTS5 and vectors").unwrap();

        let entry = get(&conn, id).unwrap().unwrap();
        assert_eq!(
            (entry.revision, entry.body.as_str(), entry.author.as_str()),
            (3, "Use FTS5 and vectors", "agent")
        );
        assert!(get(&conn, change).unwrap().is_none());
        let earlier: Vec<_> = revisions(&conn, id)
            .unwrap()
            .into_iter()
            .map(|r| (r.revision, r.author))
            .collect();
        assert_eq!(earlier, [(2, USER.to_owned()), (1, "agent".to_owned())]);
    }

    #[test]
    fn a_deleted_entry_takes_its_proposals_and_search_rows_along() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let id = propose_new(&mut conn, &new("Ship on Fridays"));
        accept(&mut conn, id, Kind::Decision, "Ship on Fridays").unwrap();
        let change = propose_new(
            &mut conn,
            &Proposal {
                replaces: Some((id, 1)),
                ..new("Never ship on Fridays")
            },
        );

        delete(&mut conn, id).unwrap();
        assert!(get(&conn, change).unwrap().is_none());
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM search", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }
}
