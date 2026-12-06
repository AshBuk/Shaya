// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Notes in the database: a title and a Markdown body, searchable by both

use crate::core::db;
use anyhow::{Result, bail};
use chrono::Utc;
use rusqlite::{Connection, params};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub id: i64,
    pub title: String,
    pub body: String,
}

/// The notes of `project`, oldest first
pub fn list(conn: &Connection, project: i64) -> Result<Vec<Note>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, title, body FROM note WHERE project = ?1 ORDER BY created_at, id",
    )?;
    let rows = stmt.query_map([project], |r| {
        Ok(Note {
            id: r.get(0)?,
            title: r.get(1)?,
            body: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn add(conn: &mut Connection, project: i64, title: &str, body: &str) -> Result<i64> {
    db::write(conn, |tx| {
        let now = Utc::now().timestamp_millis();
        tx.execute(
            "INSERT INTO note (project, title, body, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
            params![project, title, body, now],
        )?;
        Ok(tx.last_insert_rowid())
    })
}

/// Replace the title and body of a note. A note deleted meanwhile is an error,
/// so the editor keeps the text.
pub fn update(conn: &mut Connection, id: i64, title: &str, body: &str) -> Result<()> {
    db::write(conn, |tx| {
        let changed = tx.execute(
            "UPDATE note SET title = ?2, body = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, title, body, Utc::now().timestamp_millis()],
        )?;
        if changed == 0 {
            bail!("The note no longer exists");
        }
        Ok(())
    })
}

/// Delete a note. An unknown ID is no error.
pub fn delete(conn: &mut Connection, id: i64) -> Result<()> {
    db::write(conn, |tx| {
        tx.execute("DELETE FROM note WHERE id = ?1", [id])?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_in(dir: &tempfile::TempDir) -> Connection {
        db::open(&dir.path().join("shaya.db")).unwrap()
    }

    fn found(conn: &Connection, query: &str) -> Vec<(db::Kind, i64)> {
        let query = db::Query {
            words: query,
            kinds: &[db::Kind::Note],
            projects: &[db::PERSONAL],
            dates: None,
        };
        db::search(conn, &query, 80, 0..10)
            .unwrap()
            .into_iter()
            .map(|h| (h.kind, h.id))
            .collect()
    }

    #[test]
    fn notes_are_listed_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let first = add(&mut conn, db::PERSONAL, "first", "a").unwrap();
        let second = add(&mut conn, db::PERSONAL, "second", "b").unwrap();

        let ids: Vec<_> = list(&db_in(&dir), db::PERSONAL)
            .unwrap()
            .iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(ids, [first, second]);
    }

    #[test]
    fn an_edit_replaces_the_text_and_its_search_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let id = add(&mut conn, db::PERSONAL, "Deploy", "run the old script").unwrap();
        assert_eq!(found(&conn, "deploy"), [(db::Kind::Note, id)]);
        assert_eq!(found(&conn, "old script"), [(db::Kind::Note, id)]);

        update(&mut conn, id, "Release", "use the pipeline").unwrap();

        assert_eq!(list(&conn, db::PERSONAL).unwrap()[0].title, "Release");
        assert!(found(&conn, "deploy").is_empty());
        assert!(found(&conn, "script").is_empty());
        assert_eq!(found(&conn, "pipeline"), [(db::Kind::Note, id)]);
    }

    #[test]
    fn editing_a_deleted_note_fails_and_delete_clears_search() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let id = add(&mut conn, db::PERSONAL, "temp", "short lived").unwrap();

        delete(&mut conn, id).unwrap();
        delete(&mut conn, id).unwrap();

        assert!(list(&conn, db::PERSONAL).unwrap().is_empty());
        assert!(found(&conn, "lived").is_empty());
        assert!(update(&mut conn, id, "temp", "again").is_err());
    }
}
