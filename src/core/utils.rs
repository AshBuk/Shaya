// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Shared utilities for core modules

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Check if a system command is available on PATH
pub fn command_exists(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            fs::metadata(dir.join(cmd))
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

/// Create `dir` and restrict it to the current user, including when it already exists.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Per-user directory for the lock file and short-lived audio and screenshots.
pub fn runtime_dir() -> io::Result<PathBuf> {
    let dir = dirs::runtime_dir()
        .or_else(dirs::cache_dir)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Neither XDG_RUNTIME_DIR nor a cache directory is available",
            )
        })?
        .join("shaya");
    ensure_private_dir(&dir)?;
    Ok(dir)
}

/// A path no other operation in this process uses, inside the private runtime directory.
pub fn temp_path(prefix: &str, extension: &str) -> io::Result<PathBuf> {
    Ok(runtime_dir()?.join(unique_name(prefix, extension)))
}

fn unique_name(prefix: &str, extension: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{id}.{extension}", std::process::id())
}

/// `base`, or `base-2`, `base-3`… if `taken` already holds it: IDs come from the
/// clock, and two made within one millisecond would collide.
pub fn unique_id(base: String, taken: impl Fn(&str) -> bool) -> String {
    let mut id = base.clone();
    let mut n = 1;
    while taken(&id) {
        n += 1;
        id = format!("{base}-{n}");
    }
    id
}

/// Replace `path` atomically with a file only the current user can read.
/// A failure at any step leaves the previous file untouched.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Not a file path: {}", path.display()),
        ));
    };
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));

    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        fs::File::open(parent)?.sync_all()
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Start an audio recorder that receives SIGTERM when Shaya exits for any reason,
/// so a crash or `pkill` cannot leave it recording and it can still finalize its WAV header.
pub fn spawn_recorder(cmd: &str, args: &[String]) -> io::Result<Child> {
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: prctl is async-signal-safe and touches no memory shared with the parent.
    #[allow(unsafe_code)]
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    command.spawn()
}

/// How long a recorder gets to finish its file after SIGTERM before it is killed
const RECORDER_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Stop a recorder started by [`spawn_recorder`]. SIGTERM lets it finalize the WAV
/// header; one still running after [`RECORDER_STOP_TIMEOUT`] is killed, so a stuck
/// recorder cannot hold the GTK thread.
pub fn stop_recorder(mut process: Child) {
    // Signal only a child that was not reaped yet: its PID can already belong to
    // another process.
    if !matches!(process.try_wait(), Ok(None)) {
        return;
    }
    // SAFETY: kill only sends a signal.
    #[allow(unsafe_code)]
    unsafe {
        libc::kill(process.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + RECORDER_STOP_TIMEOUT;
    while Instant::now() < deadline {
        if !matches!(process.try_wait(), Ok(None)) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    tracing::warn!("Recorder {} ignored SIGTERM, killing it", process.id());
    let _ = process.kill();
    let _ = process.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_recorder_kills_a_recorder_that_ignores_sigterm() {
        let args = ["-c".to_string(), "trap '' TERM; exec sleep 30".to_string()];
        let process = spawn_recorder("sh", &args).unwrap();
        // SIGTERM sent before the trap is set would end the shell.
        let status = format!("/proc/{}/status", process.id());
        let ignores_sigterm = || {
            fs::read_to_string(&status)
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("SigIgn:").map(str::to_owned))
                })
                .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
                .is_some_and(|mask| mask & 1 << (libc::SIGTERM - 1) != 0)
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ignores_sigterm() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }

        let started = Instant::now();
        stop_recorder(process);

        let elapsed = started.elapsed();
        assert!(elapsed >= RECORDER_STOP_TIMEOUT);
        assert!(elapsed < RECORDER_STOP_TIMEOUT + Duration::from_secs(1));
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn private_dir_tightens_an_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("meetings");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        ensure_private_dir(&dir).unwrap();

        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn write_private_replaces_content_with_private_mode() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.json");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        write_private(&path, b"new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_write_leaves_no_temp_file() {
        let root = tempfile::tempdir().unwrap();
        // Renaming a file over a non-empty directory always fails.
        let path = root.path().join("target");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("kept"), "kept").unwrap();

        assert!(write_private(&path, b"new").is_err());

        assert_eq!(fs::read_to_string(path.join("kept")).unwrap(), "kept");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_taken_id_gets_the_next_free_suffix() {
        let taken = ["a", "a-2"];
        assert_eq!(unique_id("a".to_string(), |id| taken.contains(&id)), "a-3");
        assert_eq!(unique_id("b".to_string(), |id| taken.contains(&id)), "b");
    }

    #[test]
    fn temp_names_differ_between_operations() {
        assert_ne!(unique_name("voice", "wav"), unique_name("voice", "wav"));
    }

    #[test]
    fn command_lookup_uses_path() {
        assert!(command_exists("sh"));
        assert!(!command_exists("shaya-no-such-command"));
    }
}
