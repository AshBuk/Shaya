// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! The app state the views share, and when it is saved

use crate::core::state::{AppState, Loaded, Session, StateFile};
use gtk4::glib;
use std::cell::{Cell, Ref, RefCell, RefMut};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

/// A burst of changes, such as typing an API key, writes the file once.
const SAVE_DELAY: Duration = Duration::from_millis(500);

/// Owns the state and writes it to disk. Every change goes through [`Store::update`],
/// which schedules the save, so no view decides when to save.
///
/// A borrow from [`Store::state`] must end before `update`, or `update` panics.
#[derive(Clone)]
pub struct Store(Rc<Inner>);

struct Inner {
    state: RefCell<AppState>,
    session: RefCell<Session>,
    file: StateFile,
    /// A change not written yet
    dirty: Cell<bool>,
    timer: Cell<Option<glib::SourceId>>,
}

impl Store {
    pub fn load() -> Self {
        Self::open(StateFile::default_path())
    }

    fn open(path: PathBuf) -> Self {
        let Loaded { file, state, error } = StateFile::load(path);
        Self(Rc::new(Inner {
            state: RefCell::new(state),
            session: RefCell::new(Session {
                load_error: error,
                ..Session::default()
            }),
            file,
            dirty: Cell::new(false),
            timer: Cell::new(None),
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
        if self.0.dirty.get() {
            if let Err(e) = self.save_now() {
                tracing::error!("Failed to save settings: {e:#}");
            }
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
        (Store::open(path.clone()), path)
    }

    #[test]
    fn flush_writes_a_pending_change() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);

        store.update(|s| s.settings.groq_api_key = "key".to_string());
        assert!(!path.exists());
        store.flush();

        let saved = StateFile::load(path).state;
        assert_eq!(saved.settings.groq_api_key, "key");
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

        store.update(|s| s.settings.groq_api_key = "first".to_string());
        run_for(SAVE_DELAY / 2);
        store.update(|s| s.settings.groq_api_key = "second".to_string());
        // Past the deadline of the first change: its save was replaced.
        run_for(SAVE_DELAY * 3 / 4);
        assert!(!path.exists());

        run_for(SAVE_DELAY);
        let saved = StateFile::load(path).state;
        assert_eq!(saved.settings.groq_api_key, "second");
    }

    #[test]
    fn a_failed_write_stays_pending_and_flush_retries_it() {
        let _context = main_context();
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);
        // Renaming a file over a non-empty directory always fails.
        fs::create_dir(&path).unwrap();
        fs::write(path.join("blocker"), "").unwrap();

        store.update(|s| s.settings.groq_api_key = "key".to_string());
        assert!(store.save_now().is_err());

        fs::remove_dir_all(&path).unwrap();
        store.flush();
        let saved = StateFile::load(path).state;
        assert_eq!(saved.settings.groq_api_key, "key");
    }
}
