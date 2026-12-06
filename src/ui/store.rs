// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! The app state the views share, and when it is saved

use crate::core::db;
use crate::core::history::{self, Conversation, Found};
use crate::core::notes::{self, Note};
use crate::core::projects::{self, Project};
use crate::core::state::{AppState, Loaded, Message, Session, StateFile};
use gtk4::glib;
use rusqlite::Connection;
use std::cell::{Cell, Ref, RefCell, RefMut};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

/// A burst of changes, such as typing an API key, writes the file once.
const SAVE_DELAY: Duration = Duration::from_millis(500);

/// Owns the state and writes it to disk. Every change goes through [`Store::update`],
/// which schedules the save, so no view decides when to save.
/// Conversations and notes live in the database and are written at once by their own methods,
/// in the current project.
///
/// A borrow from [`Store::state`] must end before `update`, or `update` panics.
#[derive(Clone)]
pub struct Store(Rc<Inner>);

struct Inner {
    state: RefCell<AppState>,
    session: RefCell<Session>,
    /// The main thread's connection. `Err` holds why the database could not be opened.
    db: RefCell<Result<Connection, String>>,
    /// Where background tasks open their own connections
    database: PathBuf,
    file: StateFile,
    /// A change not written yet
    dirty: Cell<bool>,
    timer: Cell<Option<glib::SourceId>>,
    /// Called when the current project or the list of projects changes
    on_projects: RefCell<Vec<Rc<dyn Fn()>>>,
}

impl Store {
    pub fn load() -> Self {
        Self::open(StateFile::default_path(), &db::default_path())
    }

    fn open(settings: PathBuf, database: &Path) -> Self {
        let Loaded {
            file,
            mut state,
            error,
        } = StateFile::load(settings);
        let db = db::open(database).map_err(|e| {
            tracing::error!("Failed to open the database: {e:#}");
            format!("Saved conversations and notes are unavailable: {e:#}")
        });
        let db_error = db.as_ref().err().cloned();
        let project = state.settings.project;
        let exists = db.as_ref().is_ok_and(|c| {
            c.query_row("SELECT 1 FROM project WHERE id = ?1", [project], |_| Ok(()))
                .is_ok()
        });
        if !exists {
            state.settings.project = db::PERSONAL;
        }
        Self(Rc::new(Inner {
            state: RefCell::new(state),
            session: RefCell::new(Session {
                load_errors: error.into_iter().chain(db_error).collect(),
                ..Session::default()
            }),
            db: RefCell::new(db),
            database: database.to_path_buf(),
            file,
            dirty: Cell::new(false),
            timer: Cell::new(None),
            on_projects: RefCell::default(),
        }))
    }

    pub fn state(&self) -> Ref<'_, AppState> {
        self.0.state.borrow()
    }

    pub fn session(&self) -> Ref<'_, Session> {
        self.0.session.borrow()
    }

    pub fn session_mut(&self) -> RefMut<'_, Session> {
        self.0.session.borrow_mut()
    }

    /// Change the state and save it shortly after.
    pub fn update<R>(&self, change: impl FnOnce(&mut AppState) -> R) -> R {
        let result = change(&mut self.0.state.borrow_mut());
        self.0.dirty.set(true);
        self.cancel_timer();
        let store = Rc::downgrade(&self.0);
        let id = glib::timeout_add_local_once(SAVE_DELAY, move || {
            if let Some(store) = store.upgrade() {
                store.timer.set(None);
                Store(store).flush();
            }
        });
        self.0.timer.set(Some(id));
        result
    }

    /// Write the state now, for a caller that acts on the result. A failed write
    /// stays pending, and the exit flush tries again.
    pub fn save_now(&self) -> anyhow::Result<()> {
        self.cancel_timer();
        self.0.file.save(&self.0.state.borrow())?;
        self.0.dirty.set(false);
        Ok(())
    }

    /// Write a pending change. Runs when the timer fires, and at exit, where it never would.
    pub fn flush(&self) {
        if self.0.dirty.get()
            && let Err(e) = self.save_now()
        {
            tracing::error!("Failed to save settings: {e:#}");
        }
    }

    /// The project new material goes to and the lists show
    pub fn project(&self) -> i64 {
        self.state().settings.project
    }

    pub fn set_project(&self, id: i64) {
        if id != self.project() {
            self.switch_project(id);
            self.projects_changed();
        }
    }

    /// Make `id` current. An open chat stays in the project it started in.
    fn switch_project(&self, id: i64) {
        let previous = self.project();
        let mut session = self.session_mut();
        if !session.current_messages.is_empty() {
            session.chat_project.get_or_insert(previous);
        }
        drop(session);
        self.update(|s| s.settings.project = id);
    }

    /// Personal first, then the others by name
    pub fn projects(&self) -> anyhow::Result<Vec<Project>> {
        self.with_db(|c| projects::list(c))
    }

    /// Create a project and make it current
    pub fn add_project(&self, name: &str) -> anyhow::Result<()> {
        let id = self.with_db(|c| projects::add(c, name))?;
        self.switch_project(id);
        self.projects_changed();
        Ok(())
    }

    pub fn rename_project(&self, id: i64, name: &str) -> anyhow::Result<()> {
        self.with_db(|c| projects::rename(c, id, name))?;
        self.projects_changed();
        Ok(())
    }

    /// Delete an empty project; Personal becomes current in its place. Refused
    /// while the open chat belongs to it: saved elsewhere, it could reach
    /// agents that the project kept out.
    pub fn delete_project(&self, id: i64) -> anyhow::Result<()> {
        // A failed send empties the chat, but the next one keeps its project.
        let session = self.session();
        let chat = session
            .chat_project
            .or_else(|| (!session.current_messages.is_empty()).then(|| self.project()));
        drop(session);
        if chat == Some(id) {
            anyhow::bail!("The open chat belongs to this project. Start a new chat first.");
        }
        self.with_db(|c| projects::delete(c, id))?;
        if self.project() == id {
            self.switch_project(db::PERSONAL);
        }
        self.projects_changed();
        Ok(())
    }

    pub fn set_mcp_access(&self, id: i64, on: bool) -> anyhow::Result<()> {
        self.with_db(|c| projects::set_mcp_access(c, id, on))
    }

    /// From Settings, whose switch already shows the change
    pub fn set_capture_access(&self, id: i64, on: bool) -> anyhow::Result<()> {
        self.with_db(|c| projects::set_capture_access(c, id, on))
    }

    /// Let agents take screenshots in project `id` without asking, from the
    /// screenshot question; Settings shows it at once
    pub fn allow_capture(&self, id: i64) -> anyhow::Result<()> {
        self.set_capture_access(id, true)?;
        self.projects_changed();
        Ok(())
    }

    /// Call `f` whenever the current project or the list of projects changes
    pub fn connect_projects_changed(&self, f: impl Fn() + 'static) {
        self.0.on_projects.borrow_mut().push(Rc::new(f));
    }

    fn projects_changed(&self) {
        let listeners = self.0.on_projects.borrow().clone();
        for f in listeners {
            f();
        }
    }

    /// Saved conversations of the current project, oldest first
    pub fn history(&self) -> anyhow::Result<Vec<Conversation>> {
        let project = self.project();
        self.with_db(|c| history::conversations(c, project))
    }

    /// Conversations of the current project that match `query`, best first
    pub fn search_history(&self, query: &str, limit: usize) -> anyhow::Result<Vec<Found>> {
        let project = self.project();
        self.with_db(|c| history::search(c, project, query, limit))
    }

    /// The messages of a saved conversation, `None` for an unknown ID
    pub fn conversation_messages(&self, id: i64) -> anyhow::Result<Option<Vec<Message>>> {
        self.with_db(|c| history::messages(c, id))
    }

    /// Save the open chat as a new conversation in its project. A failed save
    /// writes nothing, so a retry cannot make it appear twice.
    pub fn save_conversation(&self, title: &str, messages: &[Message]) -> anyhow::Result<()> {
        let pinned = self.session().chat_project;
        let project = pinned.unwrap_or_else(|| self.project());
        self.with_db(|c| history::add(c, project, title, messages))
            .map(drop)
    }

    pub fn delete_conversation(&self, id: i64) -> anyhow::Result<()> {
        self.with_db(|c| history::delete(c, id))
    }

    /// Notes of the current project, oldest first
    pub fn notes(&self) -> anyhow::Result<Vec<Note>> {
        let project = self.project();
        self.with_db(|c| notes::list(c, project))
    }

    pub fn add_note(&self, title: &str, body: &str) -> anyhow::Result<i64> {
        let project = self.project();
        self.with_db(|c| notes::add(c, project, title, body))
    }

    pub fn update_note(&self, id: i64, title: &str, body: &str) -> anyhow::Result<()> {
        self.with_db(|c| notes::update(c, id, title, body))
    }

    pub fn delete_note(&self, id: i64) -> anyhow::Result<()> {
        self.with_db(|c| notes::delete(c, id))
    }

    /// The database file, for a background task to open its own connection
    pub fn database(&self) -> PathBuf {
        self.0.database.clone()
    }

    /// Run `f` with the main thread's connection
    pub fn with_db<R>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        match &mut *self.0.db.borrow_mut() {
            Ok(conn) => f(conn),
            Err(e) => anyhow::bail!("{e}"),
        }
    }

    fn cancel_timer(&self) {
        if let Some(id) = self.0.timer.take() {
            id.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::{Mutex, MutexGuard};
    use std::time::Instant;

    /// The save timer goes to the default main context, which only one thread may
    /// hold at a time, and tests run on several.
    fn main_context() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn store_in(dir: &tempfile::TempDir) -> (Store, PathBuf) {
        let path = dir.path().join("settings.json");
        (
            Store::open(path.clone(), &dir.path().join("shaya.db")),
            path,
        )
    }

    #[test]
    fn flush_writes_a_pending_change() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);

        store.update(|s| s.settings.groq.api_key = "key".to_string());
        assert!(!path.exists());
        store.flush();

        let saved = StateFile::load(path).state;
        assert_eq!(saved.settings.groq.api_key, "key");
    }

    #[test]
    fn flush_without_a_change_writes_nothing() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);

        store.flush();
        assert!(!path.exists());

        store.update(|s| s.settings.dark_mode = false);
        store.save_now().unwrap();
        fs::write(&path, "written elsewhere").unwrap();
        store.flush();
        assert_eq!(fs::read_to_string(&path).unwrap(), "written elsewhere");
    }

    /// Run the main context for `time`, so due timers fire.
    fn run_for(time: Duration) {
        let context = glib::MainContext::default();
        let end = Instant::now() + time;
        while Instant::now() < end {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_burst_of_changes_is_written_once_after_the_last() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);

        store.update(|s| s.settings.groq.api_key = "first".to_string());
        run_for(SAVE_DELAY / 2);
        store.update(|s| s.settings.groq.api_key = "second".to_string());
        // Past the deadline of the first change: its save was replaced.
        run_for(SAVE_DELAY * 3 / 4);
        assert!(!path.exists());

        run_for(SAVE_DELAY);
        let saved = StateFile::load(path).state;
        assert_eq!(saved.settings.groq.api_key, "second");
    }

    #[test]
    fn a_failed_write_stays_pending_and_flush_retries_it() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);
        // Renaming a file over a non-empty directory always fails.
        fs::create_dir(&path).unwrap();
        fs::write(path.join("blocker"), "").unwrap();

        store.update(|s| s.settings.groq.api_key = "key".to_string());
        assert!(store.save_now().is_err());

        fs::remove_dir_all(&path).unwrap();
        store.flush();
        let saved = StateFile::load(path).state;
        assert_eq!(saved.settings.groq.api_key, "key");
    }

    #[test]
    fn saving_settings_leaves_conversations_alone() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);
        store.save_conversation("chat", &[]).unwrap();

        store.update(|s| s.settings.dark_mode = false);
        store.flush();

        assert_eq!(store.history().unwrap()[0].title, "chat");
        assert!(!fs::read_to_string(path).unwrap().contains("chat"));
    }

    #[test]
    fn an_open_chat_is_saved_to_the_project_it_started_in() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = store_in(&dir);
        store.session_mut().current_messages.push(Message {
            role: crate::core::state::Role::User,
            content: "private".to_owned(),
            image: None,
        });

        store.add_project("Shared").unwrap();
        store.save_conversation("chat", &[]).unwrap();
        assert!(store.history().unwrap().is_empty());
        store.set_project(db::PERSONAL);
        assert_eq!(store.history().unwrap()[0].title, "chat");
    }

    #[test]
    fn a_project_with_the_open_chat_is_not_deleted() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = store_in(&dir);
        store.add_project("Closed").unwrap();
        let closed = store.project();
        store.session_mut().current_messages.push(Message {
            role: crate::core::state::Role::User,
            content: "private".to_owned(),
            image: None,
        });
        store.set_project(db::PERSONAL);

        assert!(store.delete_project(closed).is_err());
        // As after a failed send
        store.session_mut().current_messages.clear();
        assert!(store.delete_project(closed).is_err());
        store.session_mut().replace_chat(Vec::new());
        store.delete_project(closed).unwrap();
    }

    #[test]
    fn a_broken_settings_file_leaves_history_usable() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);
        store.save_conversation("kept", &[]).unwrap();
        drop(store);
        fs::write(&path, "{ broken").unwrap();

        let (store, _) = store_in(&dir);

        assert_eq!(store.session().load_errors.len(), 1);
        assert_eq!(store.history().unwrap()[0].title, "kept");
        store.save_conversation("new", &[]).unwrap();
        assert_eq!(store.history().unwrap().len(), 2);
    }

    #[test]
    fn an_unusable_database_is_reported_and_the_settings_still_work() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        // A directory where the database file should be
        fs::create_dir(dir.path().join("shaya.db")).unwrap();
        let store = Store::open(path.clone(), &dir.path().join("shaya.db"));

        assert_eq!(store.session().load_errors.len(), 1);
        assert!(store.history().is_err());
        assert!(store.save_conversation("chat", &[]).is_err());
        store.update(|s| s.settings.dark_mode = false);
        store.save_now().unwrap();
        assert!(!StateFile::load(path).state.settings.dark_mode);
    }
}
