// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Single-instance guard behind D-Bus
//!
//! The application name on the session bus keeps one instance and forwards a
//! second launch to it. GIO runs every launch as the first one when there is no
//! session bus, and a build older than the bus name holds none: this file lock
//! still keeps the second instance from starting. The kernel releases it when
//! the process dies.

use crate::core::utils;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Keeps this process the running instance until dropped.
pub struct InstanceLock {
    _file: File,
}

/// Returns the lock when no other instance holds it.
pub fn acquire() -> io::Result<Option<InstanceLock>> {
    try_acquire(&utils::runtime_dir()?.join("shaya.lock"))
}

fn try_acquire(path: &Path) -> io::Result<Option<InstanceLock>> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;

    match file.try_lock() {
        Ok(()) => Ok(Some(InstanceLock { _file: file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_holder_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("shaya.lock");

        let first = try_acquire(&path).unwrap();
        assert!(first.is_some());
        assert!(try_acquire(&path).unwrap().is_none());

        drop(first);
        assert!(try_acquire(&path).unwrap().is_some());
    }
}
