// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! The capture socket: `shaya mcp` asks the running overlay for a screenshot.
//! One JSON line each way. The overlay serves only its own user and replies
//! once the user has answered, or when they did not answer in time.

use crate::core::utils;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// The protocol both sides speak; a request with another one is refused
pub const VERSION: u32 = 1;

/// Longest request line, in bytes
pub const MAX_REQUEST: usize = 4096;

/// Longest reply line, in bytes: a screenshot in base64
pub const MAX_REPLY: u64 = 32 << 20;

/// How long the overlay waits for the user to allow a screenshot. Codex stops
/// waiting for a tool after 60 seconds by default.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(40);

/// How long `shaya mcp` waits for the reply: the answer and the capture
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(55);

/// In the private runtime directory, beside the single-instance lock
pub fn path() -> io::Result<PathBuf> {
    Ok(utils::runtime_dir()?.join("capture.sock"))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub version: u32,
    /// The project whose permission applies
    pub project: i64,
    /// The MCP client that asks, as the user sees it
    pub client: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Image {
        mime_type: String,
        data: String,
    },
    Denied,
    /// The user did not answer within [`ANSWER_TIMEOUT`]
    Timeout,
    /// Another request waits for the user
    Busy,
    Failed {
        error: String,
    },
}
