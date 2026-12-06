// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Saved conversations in the database. A conversation and its messages are
//! written in one transaction, so a failed save leaves nothing to retry around.

use crate::core::db;
use crate::core::state::{Message, Role};
use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

/// A saved conversation without its messages, for the list
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub id: i64,
    pub title: String,
    pub created_at: DateTime<Utc>,
    pub message_count: usize,
}

/// A message that matched a search
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub conversation: i64,
    pub title: String,
    /// Text around the match, marked with [`db::MARK`]
    pub snippet: String,
}

/// The conversations of `project`, oldest first
pub fn conversations(conn: &Connection, project: i64) -> Result<Vec<Conversation>> {
    let mut stmt = conn.prepare_cached(
        "SELECT c.id, c.title, c.created_at, count(m.id)
         FROM conversation c LEFT JOIN message m ON m.conversation = c.id
         WHERE c.project = ?1 GROUP BY c.id ORDER BY c.created_at, c.id",
    )?;
    let rows = stmt.query_map([project], |r| {
        Ok(Conversation {
            id: r.get(0)?,
            title: r.get(1)?,
            created_at: DateTime::from_timestamp_millis(r.get(2)?).unwrap_or_default(),
            message_count: r.get::<_, i64>(3)? as usize,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The messages of a conversation in order, `None` for an unknown ID
pub fn messages(conn: &Connection, id: i64) -> Result<Option<Vec<Message>>> {
    let exists = conn
        .query_row("SELECT 1 FROM conversation WHERE id = ?1", [id], |_| Ok(()))
        .optional()?;
    if exists.is_none() {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(
        "SELECT role, body FROM message WHERE conversation = ?1 ORDER BY position",
    )?;
    let rows = stmt.query_map([id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut messages = Vec::new();
    for row in rows {
        let (role, content) = row?;
        messages.push(Message {
            role: role_from_str(&role)?,
            content,
            image: None,
        });
    }
    Ok(Some(messages))
}

/// Characters of a message shown around the match in a search result
const SNIPPET_CHARS: usize = 80;

/// Conversations of `project` whose title or a message contains every word of
/// `query`, best first
pub fn search(conn: &Connection, project: i64, query: &str, limit: usize) -> Result<Vec<Found>> {
    let query = db::Query {
        words: query,
        kinds: &[db::Kind::Message, db::Kind::Conversation],
        projects: &[project],
        dates: None,
    };
    let hits = db::search(conn, &query, SNIPPET_CHARS, 0..limit)?;
    let mut by_message = conn.prepare_cached(
        "SELECT c.id, c.title FROM message m JOIN conversation c ON c.id = m.conversation
         WHERE m.id = ?1",
    )?;
    let mut by_title = conn.prepare_cached("SELECT id, title FROM conversation WHERE id = ?1")?;
    let mut found = Vec::new();
    for hit in hits {
        let stmt = match hit.kind {
            db::Kind::Conversation => &mut by_title,
            _ => &mut by_message,
        };
        let row = stmt
            .query_row([hit.id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((conversation, title)) = row {
            found.push(Found {
                conversation,
                title,
                snippet: hit.snippet,
            });
        }
    }
    Ok(found)
}

/// Save a chat as a new conversation. Images are not saved.
pub fn add(conn: &mut Connection, project: i64, title: &str, messages: &[Message]) -> Result<i64> {
    db::write(conn, |tx| {
        tx.execute(
            "INSERT INTO conversation (project, title, created_at) VALUES (?1, ?2, ?3)",
            params![project, title, Utc::now().timestamp_millis()],
        )?;
        let id = tx.last_insert_rowid();
        let mut insert = tx.prepare_cached(
            "INSERT INTO message (conversation, position, role, body) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (position, message) in messages.iter().enumerate() {
            insert.execute(params![
                id,
                position as i64,
                role_str(&message.role),
                message.content
            ])?;
        }
        Ok(id)
    })
}

/// Delete a conversation with its messages. An unknown ID is no error.
pub fn delete(conn: &mut Connection, id: i64) -> Result<()> {
    db::write(conn, |tx| {
        tx.execute("DELETE FROM conversation WHERE id = ?1", [id])?;
        Ok(())
    })
}

fn role_str(role: &Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::System => "system",
    }
}

fn role_from_str(role: &str) -> rusqlite::Result<Role> {
    Ok(match role {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" => Role::System,
        // The schema allows only these three.
        other => {
            return Err(rusqlite::Error::InvalidColumnType(
                0,
                format!("role {other:?}"),
                rusqlite::types::Type::Text,
            ));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::ImageData;

    fn db_in(dir: &tempfile::TempDir) -> Connection {
        db::open(&dir.path().join("shaya.db")).unwrap()
    }

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: text.to_string(),
            image: None,
        }
    }

    fn titles(conn: &Connection) -> Vec<String> {
        conversations(conn, db::PERSONAL)
            .unwrap()
            .into_iter()
            .map(|c| c.title)
            .collect()
    }

    #[test]
    fn conversations_are_listed_oldest_first_with_their_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        add(
            &mut conn,
            db::PERSONAL,
            "first",
            &[message(Role::User, "a")],
        )
        .unwrap();
        add(
            &mut conn,
            db::PERSONAL,
            "second",
            &[message(Role::User, "b"), message(Role::Assistant, "c")],
        )
        .unwrap();

        let list = conversations(&db_in(&dir), db::PERSONAL).unwrap();
        assert_eq!(titles(&conn), ["first", "second"]);
        assert_eq!(list[1].message_count, 2);
        assert!(list[0].created_at <= list[1].created_at);
    }

    #[test]
    fn messages_come_back_in_order_with_their_roles_and_without_images() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let mut with_image = message(Role::User, "look");
        with_image.image = Some(ImageData {
            base64_data: "AAAA".to_string(),
            mime_type: "image/png".to_string(),
        });
        let sent = [
            message(Role::System, "rules"),
            with_image,
            message(Role::Assistant, "seen"),
        ];
        let id = add(&mut conn, db::PERSONAL, "chat", &sent).unwrap();

        let loaded = messages(&conn, id).unwrap().unwrap();
        let shape: Vec<_> = loaded
            .iter()
            .map(|m| (m.role.clone(), m.content.as_str()))
            .collect();
        assert_eq!(
            shape,
            [
                (Role::System, "rules"),
                (Role::User, "look"),
                (Role::Assistant, "seen")
            ]
        );
        assert!(loaded.iter().all(|m| m.image.is_none()));
        assert!(messages(&conn, id + 1).unwrap().is_none());
    }

    #[test]
    fn delete_removes_the_conversation_and_its_search_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let gone = add(
            &mut conn,
            db::PERSONAL,
            "gone",
            &[message(Role::User, "forgotten words")],
        )
        .unwrap();
        add(
            &mut conn,
            db::PERSONAL,
            "kept",
            &[message(Role::User, "kept words")],
        )
        .unwrap();

        delete(&mut conn, gone).unwrap();
        delete(&mut conn, gone).unwrap();

        assert_eq!(titles(&conn), ["kept"]);
        assert_eq!(search(&conn, db::PERSONAL, "words", 10).unwrap().len(), 1);
        assert!(
            search(&conn, db::PERSONAL, "forgotten", 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn search_finds_the_conversation_of_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        add(
            &mut conn,
            db::PERSONAL,
            "other",
            &[message(Role::User, "nothing here")],
        )
        .unwrap();
        let id = add(
            &mut conn,
            db::PERSONAL,
            "storage",
            &[
                message(Role::User, "hi"),
                message(Role::Assistant, "we keep text in SQLite"),
            ],
        )
        .unwrap();

        let found = search(&conn, db::PERSONAL, "sqlite", 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].conversation, found[0].title.as_str()),
            (id, "storage")
        );
        assert!(
            search(&conn, db::PERSONAL, "absent", 10)
                .unwrap()
                .is_empty()
        );
        let by_title = search(&conn, db::PERSONAL, "storage", 10).unwrap();
        assert_eq!(by_title[0].conversation, id);
    }

    #[test]
    fn notes_that_match_do_not_crowd_out_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let id = add(
            &mut conn,
            db::PERSONAL,
            "chat",
            &[message(Role::User, "Go SQLite")],
        )
        .unwrap();
        for _ in 0..3 {
            crate::core::notes::add(&mut conn, db::PERSONAL, "Go", "").unwrap();
        }

        let found = search(&conn, db::PERSONAL, "go", 3).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].conversation, id);
    }

    #[test]
    fn an_empty_chat_is_saved_as_an_empty_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db_in(&dir);
        let id = add(&mut conn, db::PERSONAL, "empty", &[]).unwrap();

        assert!(messages(&conn, id).unwrap().unwrap().is_empty());
        assert_eq!(
            conversations(&conn, db::PERSONAL).unwrap()[0].message_count,
            0
        );
    }
}
