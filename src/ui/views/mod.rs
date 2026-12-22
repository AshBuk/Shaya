// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! UI Views for the unified privacy overlay window

pub mod chat;
pub mod history;
pub mod meetings;
pub mod memory;
pub mod notes;
pub mod prompts;
pub mod settings;

use adw::prelude::*;
use libadwaita as adw;

/// The window `widget` is in, for a dialog
fn window_of(widget: &impl IsA<gtk4::Widget>) -> Option<gtk4::Window> {
    widget
        .root()
        .and_then(|r| r.downcast::<gtk4::Window>().ok())
}

fn show_error(widget: &impl IsA<gtk4::Widget>, title: &str, error: &anyhow::Error) {
    let dialog = adw::MessageDialog::new(
        window_of(widget).as_ref(),
        Some(title),
        Some(&format!("{error:#}")),
    );
    dialog.add_response("close", "Close");
    dialog.present();
}
