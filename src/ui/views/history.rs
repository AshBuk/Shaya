// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! History View - Past conversations

use crate::core::state::AppState;
use adw::prelude::*;
use gtk4::{Box as GtkBox, Button, PolicyType, ScrolledWindow};
use libadwaita as adw;
use libadwaita::prelude::MessageDialogExt;
use std::cell::RefCell;
use std::rc::Rc;

/// Build the history view
pub fn build(state: Rc<RefCell<AppState>>, stack: &adw::ViewStack) -> GtkBox {
    let vbox = GtkBox::new(gtk4::Orientation::Vertical, 0);
    vbox.set_vexpand(true);

    // Content container (will be rebuilt on refresh)
    let content = GtkBox::new(gtk4::Orientation::Vertical, 0);
    content.set_vexpand(true);
    vbox.append(&content);

    rebuild_content(&content, &state);

    // Auto-refresh when view becomes visible
    let content_c = content.clone();
    stack.connect_visible_child_name_notify(move |s| {
        if s.visible_child_name().as_deref() == Some("history") {
            rebuild_content(&content_c, &state);
        }
    });

    vbox
}

/// Rebuild history content (called on refresh)
fn rebuild_content(container: &GtkBox, state: &Rc<RefCell<AppState>>) {
    // Clear existing children
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }

    let state_ref = state.borrow();

    if state_ref.history.is_empty() {
        // Empty state (wrapped in scroll for resize)
        let status = adw::StatusPage::new();
        status.set_icon_name(Some("document-open-recent-symbolic"));
        status.set_title("No Conversations Yet");
        status.set_description(Some("Start a chat and save it to see history here"));

        let scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .child(&status)
            .build();
        container.append(&scroll);
    } else {
        // List of conversations (newest first)
        let list = gtk4::ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::None);
        list.add_css_class("boxed-list");
        list.set_margin_top(12);
        list.set_margin_bottom(12);
        list.set_margin_start(12);
        list.set_margin_end(12);

        // Iterate in reverse (newest first)
        for conv in state_ref.history.iter().rev() {
            let row = adw::ActionRow::new();
            row.set_title(&conv.title);
            row.set_subtitle(&format!(
                "{} • {} messages",
                conv.created_at.format("%Y-%m-%d %H:%M"),
                conv.messages.len()
            ));

            // Delete button
            let delete_btn = Button::from_icon_name("user-trash-symbolic");
            delete_btn.set_valign(gtk4::Align::Center);
            delete_btn.add_css_class("flat");
            delete_btn.set_tooltip_text(Some("Delete conversation"));

            {
                let conv_id = conv.id.clone();
                let state_c = state.clone();
                let container_c = container.clone();

                delete_btn.connect_clicked(move |btn| {
                    let dialog = adw::MessageDialog::new(
                        btn.root()
                            .and_then(|r| r.downcast::<gtk4::Window>().ok())
                            .as_ref(),
                        Some("Delete conversation?"),
                        Some("This cannot be undone."),
                    );
                    dialog.add_response("cancel", "Cancel");
                    dialog.add_response("delete", "Delete");
                    dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
                    dialog.set_default_response(Some("cancel"));

                    let conv_id_c = conv_id.clone();
                    let state_cc = state_c.clone();
                    let container_cc = container_c.clone();

                    dialog.connect_response(None, move |d, response| {
                        if response == "delete" {
                            let mut state_mut = state_cc.borrow_mut();
                            state_mut.history.retain(|c| c.id != conv_id_c);
                            if let Err(e) = state_mut.save() {
                                tracing::error!("Failed to save after delete: {}", e);
                            }
                            drop(state_mut);
                            rebuild_content(&container_cc, &state_cc);
                        }
                        d.close();
                    });

                    dialog.present();
                });
            }

            row.add_suffix(&delete_btn);
            row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
            row.set_activatable(true);

            // The chat view opens it and resets what belonged to the previous chat.
            let conv_id = conv.id.to_variant();
            row.connect_activated(move |row| {
                if let Err(e) = row.activate_action("chat.open", Some(&conv_id)) {
                    tracing::error!("Failed to open conversation: {}", e);
                }
            });

            list.append(&row);
        }

        let scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .child(&list)
            .build();

        container.append(&scroll);
    }
}
