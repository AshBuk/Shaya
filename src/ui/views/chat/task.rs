// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Background work started from the chat.

use crate::core::state::Session;
use crate::ui::store::Store;
use anyhow::{anyhow, Result};
use gtk4::gio;

/// The chat a background action belongs to. Clearing the chat or opening another
/// conversation ends it.
#[derive(Clone, Copy)]
pub(super) struct ChatScope(u64);

impl ChatScope {
    pub fn current(session: &Session) -> Self {
        Self(session.chat_generation)
    }

    pub fn is_open(self, session: &Session) -> bool {
        session.chat_generation == self.0
    }
}

/// Run `work` on a worker thread for the chat in `scope`. Returns `None` when that
/// chat is gone, before the work starts or after it finishes, so a result never
/// lands in another chat.
pub(super) async fn run<T: Send + 'static>(
    store: &Store,
    scope: ChatScope,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Option<Result<T>> {
    if !scope.is_open(&store.session()) {
        return None;
    }
    let result = gio::spawn_blocking(work).await.unwrap_or_else(|e| {
        tracing::error!("Chat task panicked: {e:?}");
        Err(anyhow!("Background task failed"))
    });
    scope.is_open(&store.session()).then_some(result)
}
