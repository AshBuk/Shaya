// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Notes View - Markdown notes with a live preview

use super::chat;
use crate::core::notes::Note;
use crate::ui::store::Store;
use adw::prelude::*;
use gtk4::{Box as GtkBox, Button, Orientation, PolicyType, ScrolledWindow, TextView, glib};
use libadwaita as adw;
use libadwaita::prelude::MessageDialogExt;
use std::cell::Cell;
use std::rc::Rc;

const NEW_TITLE: &str = "New Note";
const NEW_BODY: &str = "# My Note\n\nContent here...";

/// Build the notes view
pub fn build(store: Store) -> GtkBox {
    let vbox = GtkBox::new(Orientation::Vertical, 0);
    vbox.set_vexpand(true);

    let content = GtkBox::new(Orientation::Vertical, 0);
    content.set_vexpand(true);
    vbox.append(&content);

    let view = View {
        container: content,
        store,
        paned_pos: Rc::new(Cell::new(200)),
    };
    view.rebuild();

    vbox
}

/// What a rebuild needs; cheap to clone into handlers
#[derive(Clone)]
struct View {
    container: GtkBox,
    store: Store,
    /// Divider position, kept across rebuilds for the session
    paned_pos: Rc<Cell<i32>>,
}

impl View {
    fn rebuild(&self) {
        while let Some(child) = self.container.first_child() {
            self.container.remove(&child);
        }
        let notes = self.store.notes().unwrap_or_else(|e| {
            tracing::error!("Failed to list notes: {e:#}");
            Vec::new()
        });
        if notes.is_empty() {
            self.container.append(&self.empty_page());
        } else {
            self.container.append(&self.list_page(notes));
        }
    }

    fn add_button(&self) -> Button {
        let add_btn = Button::with_label("+ Add Note");
        add_btn.add_css_class("suggested-action");
        let view = self.clone();
        add_btn.connect_clicked(move |btn| match view.store.add_note(NEW_TITLE, NEW_BODY) {
            Ok(_) => view.rebuild(),
            Err(e) => {
                tracing::error!("Failed to add a note: {e:#}");
                show_error(btn, "Note not added", &e);
            }
        });
        add_btn
    }

    fn empty_page(&self) -> ScrolledWindow {
        let empty_box = GtkBox::new(Orientation::Vertical, 12);
        empty_box.set_vexpand(true);

        let status = adw::StatusPage::new();
        status.set_icon_name(Some("accessories-text-editor-symbolic"));
        status.set_title("No Notes Yet");
        status.set_description(Some("Add quick-access markdown notes"));
        empty_box.append(&status);

        let add_btn = self.add_button();
        add_btn.set_halign(gtk4::Align::Center);
        add_btn.set_margin_bottom(16);
        empty_box.append(&add_btn);

        ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .child(&empty_box)
            .build()
    }

    /// The list on top, the Markdown preview of the selected note below
    fn list_page(&self, notes: Vec<Note>) -> gtk4::Paned {
        let paned = gtk4::Paned::new(Orientation::Vertical);
        paned.set_vexpand(true);
        paned.set_shrink_start_child(false);
        paned.set_shrink_end_child(false);

        let list = gtk4::ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::Single);
        list.add_css_class("boxed-list");
        list.set_margin_top(12);
        list.set_margin_start(12);
        list.set_margin_end(12);

        let tag_table = chat::markdown::create_tag_table();
        let preview_buffer = gtk4::TextBuffer::new(Some(&tag_table));
        let preview_view = TextView::builder()
            .buffer(&preview_buffer)
            .editable(false)
            .cursor_visible(false)
            .wrap_mode(gtk4::WrapMode::WordChar)
            .top_margin(12)
            .bottom_margin(12)
            .left_margin(12)
            .right_margin(12)
            .vexpand(true)
            .build();
        let preview_md = chat::markdown::MarkdownView::new(&preview_view);

        for note in &notes {
            list.append(&self.note_row(note));
        }

        list.connect_row_selected(move |_, row| {
            if let Some(note) = row.and_then(|r| notes.get(r.index() as usize)) {
                preview_md.render(&note.body);
            }
        });

        let add_btn = self.add_button();
        add_btn.set_margin_top(8);
        add_btn.set_margin_start(12);
        add_btn.set_margin_end(12);
        add_btn.set_margin_bottom(8);

        let list_box = GtkBox::new(Orientation::Vertical, 0);
        list_box.append(&list);
        list_box.append(&add_btn);

        let list_scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .child(&list_box)
            .build();
        let preview_scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .child(&preview_view)
            .build();

        paned.set_start_child(Some(&list_scroll));
        paned.set_end_child(Some(&preview_scroll));
        paned.set_position(self.paned_pos.get());
        let paned_pos = self.paned_pos.clone();
        paned.connect_position_notify(move |p| paned_pos.set(p.position()));

        if let Some(first) = list.row_at_index(0) {
            list.select_row(Some(&first));
        }
        paned
    }

    fn note_row(&self, note: &Note) -> adw::ActionRow {
        let row = adw::ActionRow::new();
        row.set_title(&glib::markup_escape_text(&note.title));
        let mut preview: String = note.body.chars().take(50).collect();
        if note.body.chars().count() > 50 {
            preview.push_str("...");
        }
        row.set_subtitle(&glib::markup_escape_text(&preview));
        row.set_activatable(true);

        let edit_btn = Button::from_icon_name("document-edit-symbolic");
        edit_btn.set_valign(gtk4::Align::Center);
        edit_btn.add_css_class("flat");
        edit_btn.set_tooltip_text(Some("Edit note"));
        let view = self.clone();
        let edited = note.clone();
        edit_btn.connect_clicked(move |btn| view.show_edit_dialog(btn, &edited));
        row.add_suffix(&edit_btn);

        let delete_btn = Button::from_icon_name("user-trash-symbolic");
        delete_btn.set_valign(gtk4::Align::Center);
        delete_btn.add_css_class("flat");
        delete_btn.set_tooltip_text(Some("Delete note"));
        let view = self.clone();
        let id = note.id;
        delete_btn.connect_clicked(move |btn| view.confirm_delete(btn, id));
        row.add_suffix(&delete_btn);

        row
    }

    fn confirm_delete(&self, btn: &Button, id: i64) {
        let dialog = adw::MessageDialog::new(
            window_of(btn).as_ref(),
            Some("Delete note?"),
            Some("This cannot be undone."),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("delete", "Delete");
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));

        let view = self.clone();
        let btn = btn.clone();
        dialog.connect_response(None, move |d, response| {
            d.close();
            if response != "delete" {
                return;
            }
            if let Err(e) = view.store.delete_note(id) {
                tracing::error!("Failed to delete note {id}: {e:#}");
                show_error(&btn, "Note not deleted", &e);
            }
            view.rebuild();
        });

        dialog.present();
    }

    fn show_edit_dialog(&self, btn: &Button, note: &Note) {
        let dialog = adw::Dialog::new();
        dialog.set_title("Edit Note");
        dialog.set_content_width(450);
        dialog.set_content_height(350);

        let toolbar = adw::ToolbarView::new();

        let header = adw::HeaderBar::new();
        let save_btn = Button::with_label("Save");
        save_btn.add_css_class("suggested-action");
        header.pack_end(&save_btn);
        toolbar.add_top_bar(&header);

        let vbox = GtkBox::new(Orientation::Vertical, 12);
        vbox.set_margin_top(12);
        vbox.set_margin_bottom(12);
        vbox.set_margin_start(12);
        vbox.set_margin_end(12);

        let title_entry = adw::EntryRow::new();
        title_entry.set_title("Title");
        title_entry.set_text(&note.title);

        let title_list = gtk4::ListBox::new();
        title_list.add_css_class("boxed-list");
        title_list.append(&title_entry);
        vbox.append(&title_list);

        // Raw Markdown
        let text_view = TextView::new();
        text_view.set_wrap_mode(gtk4::WrapMode::Word);
        text_view.add_css_class("card");
        text_view.set_top_margin(8);
        text_view.set_bottom_margin(8);
        text_view.set_left_margin(8);
        text_view.set_right_margin(8);
        text_view.set_monospace(true);
        text_view.buffer().set_text(&note.body);

        let scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .min_content_height(150)
            .child(&text_view)
            .build();
        vbox.append(&scroll);

        // Keeps the dialog open with the error when the edit cannot be written.
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&vbox));
        toolbar.set_content(Some(&toasts));
        dialog.set_child(Some(&toolbar));

        let view = self.clone();
        let dialog_c = dialog.clone();
        let id = note.id;
        save_btn.connect_clicked(move |_| {
            let buffer = text_view.buffer();
            let (start, end) = buffer.bounds();
            let body = buffer.text(&start, &end, false);
            match view.store.update_note(id, &title_entry.text(), &body) {
                Ok(()) => {
                    dialog_c.close();
                    view.rebuild();
                }
                Err(e) => {
                    tracing::error!("Failed to save note {id}: {e:#}");
                    toasts.add_toast(adw::Toast::new(&format!("Not saved: {e:#}")));
                }
            }
        });

        if let Some(window) = window_of(btn) {
            dialog.present(Some(&window));
        }
    }
}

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
