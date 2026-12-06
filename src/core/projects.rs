// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Projects: every conversation, meeting, note and memory entry belongs to one.
//! MCP clients read only projects with MCP access turned on.

use crate::core::db;
use anyhow::{Result, bail};
use rusqlite::{Connection, ErrorCode, OptionalExtension, params};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub mcp_access: bool,
    /// Agents get a screenshot without asking the user first
    pub capture_access: bool,
}

/// Personal first, then the others by name
pub fn list(conn: &Connection) -> Result<Vec<Project>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, name, mcp_access, capture_access FROM project
         ORDER BY id != ?1, name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map([db::PERSONAL], |r| {
        Ok(Project {
            id: r.get(0)?,
            name: r.get(1)?,
            mcp_access: r.get(2)?,
            capture_access: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn add(conn: &mut Connection, name: &str) -> Result<i64> {
    let name = valid(name)?;
    db::write(conn, |tx| {
        unique(
            tx.execute("INSERT INTO project (name) VALUES (?1)", [name]),
            name,
        )?;
        Ok(tx.last_insert_rowid())
    })
}

pub fn rename(conn: &mut Connection, id: i64, name: &str) -> Result<()> {
    let name = valid(name)?;
    db::write(conn, |tx| {
        let sql = "UPDATE project SET name = ?2 WHERE id = ?1";
        unique(tx.execute(sql, params![id, name]), name)?;
        Ok(())
    })
}

pub fn set_mcp_access(conn: &mut Connection, id: i64, on: bool) -> Result<()> {
    db::write(conn, |tx| {
        tx.execute(
            "UPDATE project SET mcp_access = ?2 WHERE id = ?1",
            params![id, on],
        )?;
        Ok(())
    })
}

pub fn set_capture_access(conn: &mut Connection, id: i64, on: bool) -> Result<()> {
    db::write(conn, |tx| {
        tx.execute(
            "UPDATE project SET capture_access = ?2 WHERE id = ?1",
            params![id, on],
        )?;
        Ok(())
    })
}

/// Delete an empty project. Personal stays, and a project with material is
/// refused, so nothing is lost or moved without the user.
pub fn delete(conn: &mut Connection, id: i64) -> Result<()> {
    if id == db::PERSONAL {
        bail!("Personal cannot be deleted");
    }
    db::write(conn, |tx| {
        let used: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM conversation WHERE project = ?1)
                 OR EXISTS (SELECT 1 FROM meeting WHERE project = ?1)
                 OR EXISTS (SELECT 1 FROM note WHERE project = ?1)
                 OR EXISTS (SELECT 1 FROM memory WHERE project = ?1)",
            [id],
            |r| r.get(0),
        )?;
        if used {
            bail!(
                "The project still has conversations, meetings, notes or memory. Delete them first."
            );
        }
        tx.execute("DELETE FROM project WHERE id = ?1", [id])?;
        Ok(())
    })
}

/// Those of `projects` that MCP clients may read now
pub fn with_mcp_access(conn: &Connection, projects: &[i64]) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare_cached("SELECT mcp_access FROM project WHERE id = ?1")?;
    let mut open = Vec::new();
    for &id in projects {
        if stmt
            .query_row([id], |r| r.get(0))
            .optional()?
            .unwrap_or(false)
        {
            open.push(id);
        }
    }
    Ok(open)
}

fn valid(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        bail!("A project needs a name");
    }
    Ok(name)
}

fn unique(result: rusqlite::Result<usize>, name: &str) -> Result<()> {
    match result {
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
            bail!("A project named {name:?} already exists")
        }
        result => Ok(result.map(drop)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_with_material_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db::open(&dir.path().join("shaya.db")).unwrap();
        let work = add(&mut conn, " Work ").unwrap();
        assert!(add(&mut conn, "Work").is_err());
        conn.execute(
            "INSERT INTO note (project, title, body, created_at, updated_at) VALUES (?1, 't', 'b', 0, 0)",
            [work],
        )
        .unwrap();

        assert!(delete(&mut conn, work).is_err());
        assert!(delete(&mut conn, db::PERSONAL).is_err());
        conn.execute("DELETE FROM note", []).unwrap();
        delete(&mut conn, work).unwrap();
        let names: Vec<_> = list(&conn).unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Personal"]);
        assert_ne!(
            add(&mut conn, "Next").unwrap(),
            work,
            "an ID is never reused"
        );
    }

    #[test]
    fn mcp_reads_only_projects_with_access() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db::open(&dir.path().join("shaya.db")).unwrap();
        let work = add(&mut conn, "Work").unwrap();
        let all = [db::PERSONAL, work, 99];
        assert!(with_mcp_access(&conn, &all).unwrap().is_empty());

        set_mcp_access(&mut conn, work, true).unwrap();
        assert_eq!(with_mcp_access(&conn, &all).unwrap(), [work]);
    }
}
