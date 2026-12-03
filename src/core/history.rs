// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Saved conversations, one `<id>.json` file each, apart from the settings

use crate::core::state::Message;
use crate::core::utils;
use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Conversation history entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub messages: Vec<Message>,
    pub created_at: DateTime<Utc>,
}

/// The conversations on disk and in memory. The list changes only after its file did.
#[derive(Debug)]
pub struct History {
    dir: PathBuf,
    /// Oldest first, by `(created_at, id)`
    conversations: Vec<Conversation>,
}

impl History {
    /// `history/` in the user's data directory, beside the meetings
    pub fn default_dir() -> PathBuf {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("shaya")
            .join("history")
    }

    /// Read every conversation in `dir`. An unreadable file stays on disk and is
    /// reported, and the others load anyway. A missing directory is an empty history.
    pub fn load(dir: PathBuf) -> (Self, Option<String>) {
        let mut history = Self {
            dir,
            conversations: Vec::new(),
        };
        let entries = match fs::read_dir(&history.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (history, None),
            Err(e) => {
                tracing::error!("Failed to read {:?}: {}", history.dir, e);
                let error = format!(
                    "Saved conversations could not be read ({e}) from {}",
                    history.dir.display()
                );
                return (history, Some(error));
            }
        };

        let mut failed = Vec::new();
        for entry in entries {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(e) => {
                    failed.push(e.to_string());
                    continue;
                }
            };
            let Some(id) = conversation_id(&path) else {
                continue;
            };
            match read(&path, id) {
                Ok(conversation) => history.conversations.push(conversation),
                Err(e) => {
                    tracing::error!("Failed to load {:?}: {:#}", path, e);
                    failed.push(format!("{} ({e:#})", path.display()));
                }
            }
        }
        history
            .conversations
            .sort_by(|a, b| order(a).cmp(&order(b)));

        let error = (!failed.is_empty()).then(|| {
            format!(
                "Some saved conversations could not be read and were left on disk: {}",
                failed.join(", ")
            )
        });
        (history, error)
    }

    pub fn conversations(&self) -> &[Conversation] {
        &self.conversations
    }

    pub fn get(&self, id: &str) -> Option<&Conversation> {
        self.conversations.iter().find(|c| c.id == id)
    }

    /// Save a chat as a new conversation. A failed save leaves its ID in `attempt`,
    /// and the retry writes that ID again: the failed write may have reached the disk.
    pub fn add(
        &mut self,
        attempt: &mut Option<String>,
        title: String,
        messages: Vec<Message>,
    ) -> Result<()> {
        let created_at = Utc::now();
        let id = attempt.take().unwrap_or_else(|| self.new_id(created_at));
        let conversation = Conversation {
            id,
            title,
            messages,
            created_at,
        };
        if let Err(e) = self.write(&conversation) {
            *attempt = Some(conversation.id);
            return Err(e);
        }
        let at = self
            .conversations
            .partition_point(|c| order(c) < order(&conversation));
        self.conversations.insert(at, conversation);
        Ok(())
    }

    /// Remove a conversation's file, then the conversation
    pub fn delete(&mut self, id: &str) -> Result<()> {
        match fs::remove_file(self.path(id)?) {
            Ok(()) => tracing::info!("Conversation deleted: {}", id),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.conversations.retain(|c| c.id != id);
        Ok(())
    }

    /// An ID no loaded conversation and no file uses, including a file that
    /// could not be read, so a new save cannot overwrite it.
    fn new_id(&self, created_at: DateTime<Utc>) -> String {
        utils::unique_id(created_at.timestamp_millis().to_string(), |id| {
            self.get(id).is_some() || self.file(id).exists()
        })
    }

    fn write(&self, conversation: &Conversation) -> Result<()> {
        let path = self.path(&conversation.id)?;
        utils::ensure_private_dir(&self.dir)?;
        let content = serde_json::to_string_pretty(conversation)?;
        utils::write_private(&path, content.as_bytes())?;
        tracing::info!("Conversation saved to {:?}", path);
        Ok(())
    }

    /// The file of `id`, refusing an ID that could point elsewhere
    fn path(&self, id: &str) -> Result<PathBuf> {
        if !valid_id(id) {
            bail!("Invalid conversation ID {id:?}");
        }
        Ok(self.file(id))
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }
}

fn order(c: &Conversation) -> (DateTime<Utc>, &str) {
    (c.created_at, &c.id)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The ID a file holds, or `None` for a file that is no conversation, such as
/// the temporary file of an interrupted write
fn conversation_id(path: &Path) -> Option<&str> {
    if path.extension()? != "json" {
        return None;
    }
    let id = path.file_stem()?.to_str()?;
    valid_id(id).then_some(id)
}

fn read(path: &Path, id: &str) -> Result<Conversation> {
    let conversation: Conversation = serde_json::from_str(&fs::read_to_string(path)?)?;
    if conversation.id != id {
        bail!("it holds conversation {:?}", conversation.id);
    }
    Ok(conversation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::Role;
    use std::os::unix::fs::PermissionsExt;

    fn dir_in(root: &tempfile::TempDir) -> PathBuf {
        root.path().join("history")
    }

    fn message(text: &str) -> Vec<Message> {
        vec![Message {
            role: Role::User,
            content: text.to_string(),
            image: None,
        }]
    }

    fn add(history: &mut History, title: &str) -> String {
        history
            .add(&mut None, title.to_string(), message(title))
            .unwrap();
        history.conversations.last().unwrap().id.clone()
    }

    fn titles(history: &History) -> Vec<&str> {
        history
            .conversations()
            .iter()
            .map(|c| c.title.as_str())
            .collect()
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn saved_conversations_load_in_order_with_private_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(&root);
        let (mut history, error) = History::load(dir.clone());
        assert!(error.is_none());

        let first = add(&mut history, "first");
        let second = add(&mut history, "second");

        let (loaded, error) = History::load(dir.clone());
        assert!(error.is_none());
        assert_eq!(titles(&loaded), ["first", "second"]);
        assert_eq!(loaded.get(&first).unwrap().messages[0].content, "first");
        assert_ne!(first, second);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(format!("{first}.json"))), 0o600);
    }

    #[test]
    fn delete_removes_the_file_and_the_entry() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(&root);
        let (mut history, _) = History::load(dir.clone());
        let gone = add(&mut history, "gone");
        add(&mut history, "kept");

        history.delete(&gone).unwrap();

        assert_eq!(titles(&history), ["kept"]);
        assert_eq!(titles(&History::load(dir).0), ["kept"]);
        assert!(history.delete(&gone).is_ok());
    }

    #[test]
    fn ids_that_could_leave_the_directory_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let (mut history, _) = History::load(dir_in(&root));
        fs::write(root.path().join("outside.json"), "kept").unwrap();

        assert!(history.delete("../outside").is_err());
        assert!(history.delete("").is_err());
        assert!(root.path().join("outside.json").exists());
    }

    #[test]
    fn a_broken_file_is_reported_kept_and_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(&root);
        let (mut history, _) = History::load(dir.clone());
        add(&mut history, "valid");
        // Named like the ID the next save would take
        let now = Utc::now().timestamp_millis();
        let broken: Vec<_> = (now..now + 50)
            .map(|ms| dir.join(format!("{ms}.json")))
            .filter(|path| !path.exists())
            .collect();
        for path in &broken {
            fs::write(path, "{ broken").unwrap();
        }

        let (mut history, error) = History::load(dir.clone());
        assert_eq!(titles(&history), ["valid"]);
        assert!(error.unwrap().contains(&broken[0].display().to_string()));

        add(&mut history, "new");
        for path in &broken {
            assert_eq!(fs::read_to_string(path).unwrap(), "{ broken");
        }
        assert_eq!(titles(&History::load(dir).0), ["valid", "new"]);
    }

    #[test]
    fn a_file_under_another_id_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(&root);
        let (mut history, _) = History::load(dir.clone());
        let id = add(&mut history, "moved");
        fs::rename(dir.join(format!("{id}.json")), dir.join("other.json")).unwrap();

        let (history, error) = History::load(dir);

        assert!(history.conversations().is_empty());
        assert!(error.unwrap().contains("other.json"));
    }

    #[test]
    fn files_that_are_no_conversation_are_ignored() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(&root);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(".1.json.42.tmp"), "partial").unwrap();
        fs::write(dir.join("notes.txt"), "").unwrap();

        let (history, error) = History::load(dir);

        assert!(history.conversations().is_empty());
        assert!(error.is_none());
    }

    #[test]
    fn an_unreadable_directory_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(&root);
        fs::write(&dir, "a file, not a directory").unwrap();

        let (history, error) = History::load(dir);

        assert!(history.conversations().is_empty());
        assert!(error.is_some());
    }

    #[test]
    fn a_retry_after_a_failed_save_reuses_its_id() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(&root);
        // A file where the directory should be makes the save fail.
        fs::write(&dir, "").unwrap();
        let mut history = History {
            dir: dir.clone(),
            conversations: Vec::new(),
        };
        let mut attempt = None;

        let failed = history.add(&mut attempt, "chat".to_string(), message("chat"));
        assert!(failed.is_err());
        assert!(history.conversations().is_empty());
        let id = attempt.clone().unwrap();

        fs::remove_file(&dir).unwrap();
        // The failed write reached the disk before it reported an error.
        utils::ensure_private_dir(&dir).unwrap();
        fs::write(dir.join(format!("{id}.json")), "partial").unwrap();
        history
            .add(&mut attempt, "chat".to_string(), message("chat"))
            .unwrap();

        assert!(attempt.is_none());
        assert_eq!(history.conversations()[0].id, id);
        assert_eq!(files(&dir), [format!("{id}.json")]);
        assert_eq!(titles(&History::load(dir).0), ["chat"]);
    }

    #[test]
    fn ids_made_in_one_millisecond_stay_unique() {
        let root = tempfile::tempdir().unwrap();
        let (mut history, _) = History::load(dir_in(&root));
        let ids: Vec<_> = (0..3).map(|_| add(&mut history, "")).collect();

        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[1], ids[2]);
    }

    #[test]
    fn saving_one_conversation_leaves_the_others_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(&root);
        let (mut history, _) = History::load(dir.clone());
        let id = add(&mut history, "old");
        let path = dir.join(format!("{id}.json"));
        let before = (
            fs::read(&path).unwrap(),
            fs::metadata(&path).unwrap().modified().unwrap(),
        );

        add(&mut history, "new");

        let after = (
            fs::read(&path).unwrap(),
            fs::metadata(&path).unwrap().modified().unwrap(),
        );
        assert_eq!(before, after);
    }
}
