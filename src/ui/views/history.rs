// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! History View - Past conversations and search over their messages

use crate::core::db;
use crate::ui::store::Store;
use adw::prelude::*;
use gtk4::{Box as GtkBox, Button, PolicyType, ScrolledWindow, glib};
use libadwaita as adw;
use libadwaita::prelude::MessageDialogExt;

/// Most search results shown at once
const SEARCH_LIMIT: usize = 50;

/// Build the history view
pub fn build(store: Store, stack: &adw::ViewStack) -> GtkBox {
    let vbox = GtkBox::new(gtk4::Orientation::Vertical, 0);
    vbox.set_vexpand(true);

    let search = gtk4::SearchEntry::new();
    search.set_placeholder_text(Some("Search conversations"));
    search.set_margin_top(12);
    search.set_margin_start(12);
    search.set_margin_end(12);
    vbox.append(&search);

    // Content container (will be rebuilt on refresh)
    let content = GtkBox::new(gtk4::Orientation::Vertical, 0);
    content.set_vexpand(true);
    vbox.append(&content);

    rebuild_content(&content, &store, "");

    search.connect_search_changed({
        let content = content.clone();
        let store = store.clone();
        move |entry| rebuild_content(&content, &store, &entry.text())
    });

    store.connect_projects_changed({
        let (content, store, search) = (content.clone(), store.clone(), search.clone());
        move || rebuild_content(&content, &store, &search.text())
    });

    // Auto-refresh when view becomes visible
    stack.connect_visible_child_name_notify(move |s| {
        if s.visible_child_name().as_deref() == Some("history") {
            rebuild_content(&content, &store, &search.text());
        }
    });

    vbox
}

/// Rebuild history content: every conversation, or the messages that match `query`
fn rebuild_content(container: &GtkBox, store: &Store, query: &str) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }

    let query = query.trim();
    let list = if query.is_empty() {
        conversation_list(container, store)
    } else {
        search_results(store, query)
    };
    let child: gtk4::Widget = match list {
        Some(list) => list.upcast(),
        None if query.is_empty() => status_page(
            "document-open-recent-symbolic",
            "No Conversations Yet",
            "Start a chat and save it to see history here",
        ),
        None => status_page(
            "edit-find-symbolic",
            "No Matches",
            "No saved conversation contains these words",
        ),
    };

    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .vexpand(true)
        .child(&child)
        .build();
    container.append(&scroll);
}

fn status_page(icon: &str, title: &str, description: &str) -> gtk4::Widget {
    let status = adw::StatusPage::new();
    status.set_icon_name(Some(icon));
    status.set_title(title);
    status.set_description(Some(description));
    status.upcast()
}

fn new_list() -> gtk4::ListBox {
    let list = gtk4::ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::None);
    list.add_css_class("boxed-list");
    list.set_margin_top(12);
    list.set_margin_bottom(12);
    list.set_margin_start(12);
    list.set_margin_end(12);
    list
}

/// A row that opens conversation `id` in the chat view. `subtitle` is markup,
/// `action` goes before the arrow.
fn conversation_row(
    id: i64,
    title: &str,
    subtitle: &str,
    action: Option<&Button>,
) -> adw::ActionRow {
    let row = adw::ActionRow::new();
    row.set_title(&glib::markup_escape_text(title));
    row.set_subtitle(subtitle);
    if let Some(action) = action {
        row.add_suffix(action);
    }
    row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
    row.set_activatable(true);
    // The chat view opens it and resets what belonged to the previous chat.
    let id = id.to_variant();
    row.connect_activated(move |row| {
        if let Err(e) = row.activate_action("chat.open", Some(&id)) {
            tracing::error!("Failed to open conversation: {}", e);
        }
    });
    row
}

/// Every saved conversation, newest first, or `None` when there is none
fn conversation_list(container: &GtkBox, store: &Store) -> Option<gtk4::ListBox> {
    let history = store.history().unwrap_or_else(|e| {
        tracing::error!("Failed to list conversations: {e:#}");
        Vec::new()
    });
    if history.is_empty() {
        return None;
    }

    let list = new_list();
    for conv in history.iter().rev() {
        let subtitle = format!(
            "{} • {} messages",
            conv.created_at.format("%Y-%m-%d %H:%M"),
            conv.message_count
        );
        let delete_btn = Button::from_icon_name("user-trash-symbolic");
        delete_btn.set_valign(gtk4::Align::Center);
        delete_btn.add_css_class("flat");
        delete_btn.set_tooltip_text(Some("Delete conversation"));
        let id = conv.id;
        let store = store.clone();
        let container = container.clone();
        delete_btn.connect_clicked(move |btn| confirm_delete(btn, id, &store, &container));

        list.append(&conversation_row(
            conv.id,
            &conv.title,
            &subtitle,
            Some(&delete_btn),
        ));
    }
    Some(list)
}

fn confirm_delete(btn: &Button, id: i64, store: &Store, container: &GtkBox) {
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

    let store = store.clone();
    let container = container.clone();
    dialog.connect_response(None, move |d, response| {
        d.close();
        if response != "delete" {
            return;
        }
        if let Err(e) = store.delete_conversation(id) {
            tracing::error!("Failed to delete conversation: {e:#}");
            let error = adw::MessageDialog::new(
                d.transient_for().as_ref(),
                Some("Conversation not deleted"),
                Some(&format!("{e:#}")),
            );
            error.add_response("close", "Close");
            error.present();
        }
        rebuild_content(&container, &store, "");
    });

    dialog.present();
}

/// Messages that match `query`, best first, or `None` when nothing matches
fn search_results(store: &Store, query: &str) -> Option<gtk4::ListBox> {
    let found = store
        .search_history(query, SEARCH_LIMIT)
        .unwrap_or_else(|e| {
            tracing::error!("Search failed: {e:#}");
            Vec::new()
        });
    if found.is_empty() {
        return None;
    }
    let list = new_list();
    for hit in &found {
        list.append(&conversation_row(
            hit.conversation,
            &hit.title,
            &snippet_markup(&hit.snippet),
            None,
        ));
    }
    Some(list)
}

/// A snippet as Pango markup, its matched parts in bold, on one line
fn snippet_markup(snippet: &str) -> String {
    let flat = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut parts = flat.split(db::MARK.0);
    let mut markup = parts
        .next()
        .map(glib::markup_escape_text)
        .unwrap_or_default()
        .to_string();
    for part in parts {
        let (matched, rest) = part.split_once(db::MARK.1).unwrap_or((part, ""));
        markup.push_str(&format!(
            "<b>{}</b>{}",
            glib::markup_escape_text(matched),
            glib::markup_escape_text(rest)
        ));
    }
    markup
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snippet_becomes_safe_markup_with_bold_matches() {
        let snippet = format!("a <tag> &\n{}match{} [x]", db::MARK.0, db::MARK.1);
        assert_eq!(
            snippet_markup(&snippet),
            "a &lt;tag&gt; &amp; <b>match</b> [x]"
        );
    }
}
