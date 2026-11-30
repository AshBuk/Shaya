// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! History View - Past conversations

use crate::ui::store::Store;
use adw::prelude::*;
use gtk4::{Box as GtkBox, Button, PolicyType, ScrolledWindow};
use libadwaita as adw;
use libadwaita::prelude::MessageDialogExt;

/// Build the history view
pub fn build(store: Store, stack: &adw::ViewStack) -> GtkBox {
    let vbox = GtkBox::new(gtk4::Orientation::Vertical, 0);
    vbox.set_vexpand(true);

    // Content container (will be rebuilt on refresh)
    let content = GtkBox::new(gtk4::Orientation::Vertical, 0);
    content.set_vexpand(true);
    vbox.append(&content);

    rebuild_content(&content, &store);

    // Auto-refresh when view becomes visible
    let content_c = content.clone();
    stack.connect_visible_child_name_notify(move |s| {
        if s.visible_child_name().as_deref() == Some("history") {
            rebuild_content(&content_c, &store);
        }
    });

    vbox
}

/// Rebuild history content (called on refresh)
fn rebuild_content(container: &GtkBox, store: &Store) {
    // Clear existing children
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }

    let history = store.history();

    if history.is_empty() {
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
        for conv in history.iter().rev() {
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
                let store_c = store.clone();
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
                    let store_cc = store_c.clone();
                    let container_cc = container_c.clone();

                    dialog.connect_response(None, move |d, response| {
                        d.close();
                        if response != "delete" {
                            return;
                        }
                        if let Err(e) = store_cc.delete_conversation(&conv_id_c) {
                            tracing::error!("Failed to delete conversation: {e:#}");
                            let error = adw::MessageDialog::new(
                                d.transient_for().as_ref(),
                                Some("Conversation not deleted"),
                                Some(&format!("{e:#}")),
                            );
                            error.add_response("close", "Close");
                            error.present();
                        }
                        rebuild_content(&container_cc, &store_cc);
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
