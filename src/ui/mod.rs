// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! UI Implementation
//!
//! Unified privacy overlay window with ViewStack:
//! - Chat View - AI interaction
//! - Settings View - API keys, models
//! - History View - Past conversations
//! - Memory View - Entries agents propose and the user confirms
//! - Prompts View - System prompts editor

mod capture_requests;
mod header;
mod layer_shell;
mod orbit;
pub mod privacy_overlay;
mod store;
pub mod theme;
pub mod views;
