// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Shaya - Native AI assistant for Linux
//!
//! GTK4 + Layer-Shell overlay on Wayland. Whether it appears in screen sharing depends on
//! the compositor, see docs/OVERLAY_GUIDE.md.

mod core;
mod mcp;
mod ui;

pub use ui::privacy_overlay;

/// Run the overlay, or with `mcp` the MCP server for external agents
pub fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "mcp") {
        // Stdout carries the protocol.
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
        if let Err(e) = mcp::run(&args[1..]) {
            tracing::error!("{e:#}");
            std::process::exit(1);
        }
        return;
    }

    tracing_subscriber::fmt::init();
    tracing::info!("Starting Shaya");

    if let Err(e) = privacy_overlay::run() {
        tracing::error!("Failed to start the overlay: {}", e);
        std::process::exit(1);
    }
}
