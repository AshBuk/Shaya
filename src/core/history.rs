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
use std::path::Path;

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

pub struct History {
    conn: Connection,
}

impl History {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            conn: db::open(path)?,
        })
    }

    /// Every conversation, oldest first
    pub fn conversations(&self) -> Result<Vec<Conversation>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT c.id, c.title, c.created_at, count(m.id)
             FROM conversation c LEFT JOIN message m ON m.conversation = c.id
             GROUP BY c.id ORDER BY c.created_at, c.id",
        )?;
        let rows = stmt.query_map([], |r| {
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
    pub fn messages(&self, id: i64) -> Result<Option<Vec<Message>>> {
        let exists = self
            .conn
            .query_row("SELECT 1 FROM conversation WHERE id = ?1", [id], |_| Ok(()))
            .optional()?;
        if exists.is_none() {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare_cached(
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

    /// Messages that contain every word of `query`, best first, in all projects
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Found>> {
        let hits = db::search(&self.conn, query, &db::projects(&self.conn)?, limit)?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT c.id, c.title FROM message m JOIN conversation c ON c.id = m.conversation
             WHERE m.id = ?1",
        )?;
        let mut found = Vec::new();
        for hit in hits.into_iter().filter(|h| h.kind == db::Kind::Message) {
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
    pub fn add(&mut self, title: &str, messages: &[Message]) -> Result<i64> {
        db::write(&mut self.conn, |tx| {
            tx.execute(
                "INSERT INTO conversation (project, title, created_at) VALUES (?1, ?2, ?3)",
                params![db::PERSONAL, title, Utc::now().timestamp_millis()],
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
    pub fn delete(&mut self, id: i64) -> Result<()> {
        db::write(&mut self.conn, |tx| {
            tx.execute("DELETE FROM conversation WHERE id = ?1", [id])?;
            Ok(())
        })
    }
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

    fn history_in(dir: &tempfile::TempDir) -> History {
        History::open(&dir.path().join("shaya.db")).unwrap()
    }

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: text.to_string(),
            image: None,
        }
    }

    fn titles(history: &History) -> Vec<String> {
        history
            .conversations()
            .unwrap()
            .into_iter()
            .map(|c| c.title)
            .collect()
    }

    #[test]
    fn conversations_are_listed_oldest_first_with_their_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = history_in(&dir);
        history.add("first", &[message(Role::User, "a")]).unwrap();
        history
            .add(
                "second",
                &[message(Role::User, "b"), message(Role::Assistant, "c")],
            )
            .unwrap();

        let list = history_in(&dir).conversations().unwrap();
        assert_eq!(titles(&history), ["first", "second"]);
        assert_eq!(list[1].message_count, 2);
        assert!(list[0].created_at <= list[1].created_at);
    }

    #[test]
    fn messages_come_back_in_order_with_their_roles_and_without_images() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = history_in(&dir);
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
        let id = history.add("chat", &sent).unwrap();

        let loaded = history.messages(id).unwrap().unwrap();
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
        assert!(history.messages(id + 1).unwrap().is_none());
    }

    #[test]
    fn delete_removes_the_conversation_and_its_search_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = history_in(&dir);
        let gone = history
            .add("gone", &[message(Role::User, "forgotten words")])
            .unwrap();
        history
            .add("kept", &[message(Role::User, "kept words")])
            .unwrap();

        history.delete(gone).unwrap();
        history.delete(gone).unwrap();

        assert_eq!(titles(&history), ["kept"]);
        let hits = db::search(&history.conn, "words", &[db::PERSONAL], 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            db::search(&history.conn, "forgotten", &[db::PERSONAL], 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn search_finds_the_conversation_of_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = history_in(&dir);
        history
            .add("other", &[message(Role::User, "nothing here")])
            .unwrap();
        let id = history
            .add(
                "storage",
                &[
                    message(Role::User, "hi"),
                    message(Role::Assistant, "we keep text in SQLite"),
                ],
            )
            .unwrap();

        let found = history.search("sqlite", 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].conversation, found[0].title.as_str()),
            (id, "storage")
        );
        assert!(history.search("absent", 10).unwrap().is_empty());
    }

    #[test]
    fn an_empty_chat_is_saved_as_an_empty_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = history_in(&dir);
        let id = history.add("empty", &[]).unwrap();

        assert!(history.messages(id).unwrap().unwrap().is_empty());
        assert_eq!(history.conversations().unwrap()[0].message_count, 0);
    }
}
