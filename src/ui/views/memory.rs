// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Memory View - what agents proposed over MCP and what the user confirmed
//!
//! A list of the current project's proposals and entries, and a card for one of
//! them. While the section is shown, it notices writes from other connections,
//! such as a proposal from `shaya mcp`, and refreshes the list.

use super::{show_error, window_of};
use crate::core::context::{self, Ref};
use crate::core::db;
use crate::core::memory::{self, Entry, Kind};
use crate::ui::store::Store;
use adw::prelude::*;
use chrono::{DateTime, Local};
use gtk4::{Box as GtkBox, Button, Label, Orientation, PolicyType, ScrolledWindow, glib};
use libadwaita as adw;
use libadwaita::prelude::MessageDialogExt;
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

/// How often the shown list looks for writes from agents
const POLL: Duration = Duration::from_secs(2);

/// Most characters of a source shown when it is opened
const SOURCE_CHARS: usize = 20_000;

/// Build the memory view
pub fn build(store: Store, stack: &adw::ViewStack) -> GtkBox {
    let vbox = GtkBox::new(Orientation::Vertical, 0);
    vbox.set_vexpand(true);

    let search = gtk4::SearchEntry::new();
    search.set_placeholder_text(Some("Search memory"));
    search.set_margin_top(12);
    search.set_margin_start(12);
    search.set_margin_end(12);
    vbox.append(&search);

    let content = GtkBox::new(Orientation::Vertical, 0);
    content.set_vexpand(true);
    vbox.append(&content);

    let view = View {
        search: search.clone(),
        content,
        store: store.clone(),
        card_open: Rc::new(Cell::new(false)),
        project: Rc::new(Cell::new(store.project())),
        version: Rc::new(Cell::new(0)),
    };
    view.show_list();
    search.connect_search_changed({
        let view = view.clone();
        move |_| view.show_list()
    });
    // A change to the list of projects, such as a screenshot permission,
    // leaves an open card of the same project and its edits alone.
    store.connect_projects_changed({
        let view = view.clone();
        move || {
            if !view.card_open.get() || view.store.project() != view.project.get() {
                view.show_list();
            }
        }
    });

    let poll: Rc<Cell<Option<glib::SourceId>>> = Rc::default();
    stack.connect_visible_child_name_notify(move |stack| {
        if let Some(id) = poll.take() {
            id.remove();
        }
        if stack.visible_child_name().as_deref() != Some("memory") {
            return;
        }
        view.refresh();
        let view = view.clone();
        poll.set(Some(glib::timeout_add_local(POLL, move || {
            view.refresh();
            glib::ControlFlow::Continue
        })));
    });

    vbox
}

/// What the list and the card need; cheap to clone into handlers
#[derive(Clone)]
struct View {
    search: gtk4::SearchEntry,
    content: GtkBox,
    store: Store,
    /// A card is shown; a refresh leaves it and the text being edited alone
    card_open: Rc<Cell<bool>>,
    /// The project the list was built for
    project: Rc<Cell<i64>>,
    /// The database version the list was built at
    version: Rc<Cell<i64>>,
}

impl View {
    fn data_version(&self) -> i64 {
        self.store.with_db(|c| db::data_version(c)).unwrap_or(0)
    }

    /// Rebuild the list when another connection wrote since it was built
    fn refresh(&self) {
        if !self.card_open.get() && self.data_version() != self.version.get() {
            self.show_list();
        }
    }

    fn show(&self, child: &impl IsA<gtk4::Widget>) {
        while let Some(old) = self.content.first_child() {
            self.content.remove(&old);
        }
        let scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .child(child)
            .build();
        self.content.append(&scroll);
    }

    fn show_list(&self) {
        self.card_open.set(false);
        self.search.set_visible(true);
        self.version.set(self.data_version());
        let project = self.store.project();
        self.project.set(project);
        let entries = self
            .store
            .with_db(|c| memory::list(c, project))
            .unwrap_or_else(|e| {
                tracing::error!("Failed to list memory: {e:#}");
                Vec::new()
            });
        let query = self.search.text().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let (proposals, confirmed): (Vec<&Entry>, Vec<&Entry>) = entries
            .iter()
            .filter(|e| {
                let body = e.body.to_lowercase();
                words.iter().all(|w| body.contains(w))
            })
            .partition(|e| !e.confirmed);

        if proposals.is_empty() && confirmed.is_empty() {
            let status = adw::StatusPage::new();
            if entries.is_empty() {
                status.set_icon_name(Some("user-bookmarks-symbolic"));
                status.set_title("No Memory Yet");
                status.set_description(Some(
                    "Agents connected over MCP propose decisions, preferences and facts here. \
                     Only what you accept becomes memory.",
                ));
            } else {
                status.set_icon_name(Some("edit-find-symbolic"));
                status.set_title("No Matches");
                status.set_description(Some("No entry contains these words"));
            }
            self.show(&status);
            return;
        }

        let page = GtkBox::new(Orientation::Vertical, 18);
        page.set_margin_top(12);
        page.set_margin_bottom(12);
        page.set_margin_start(12);
        page.set_margin_end(12);
        for (title, description, entries) in [
            (
                "Proposals",
                Some("Accept, edit or reject what agents proposed"),
                proposals,
            ),
            ("Memory", None, confirmed),
        ] {
            if entries.is_empty() {
                continue;
            }
            let group = adw::PreferencesGroup::new();
            group.set_title(title);
            group.set_description(description);
            for entry in entries {
                group.add(&self.row(entry));
            }
            page.append(&group);
        }
        self.show(&page);
    }

    fn row(&self, entry: &Entry) -> adw::ActionRow {
        let row = adw::ActionRow::new();
        row.set_use_markup(false);
        row.set_title(&entry.body);
        row.set_title_lines(2);
        let what = match entry.replaces {
            Some(_) if !entry.confirmed => "Change to an entry",
            _ => entry.kind.label(),
        };
        let subtitle = if entry.confirmed {
            format!("{what} · {}", time(entry.updated_at))
        } else {
            format!(
                "{what} · from {} · {}",
                author(&entry.author),
                time(entry.updated_at)
            )
        };
        row.set_subtitle(&subtitle);
        row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
        row.set_activatable(true);
        let (view, id) = (self.clone(), entry.id);
        row.connect_activated(move |_| view.show_card(id));
        row
    }

    fn show_card(&self, id: i64) {
        let entry = match self.store.with_db(|c| memory::get(c, id)) {
            Ok(Some(entry)) => entry,
            Ok(None) => return self.show_list(),
            Err(e) => {
                tracing::error!("Failed to read memory:{id}: {e:#}");
                return self.show_list();
            }
        };
        self.card_open.set(true);
        self.search.set_visible(false);

        let page = GtkBox::new(Orientation::Vertical, 12);
        page.set_margin_top(12);
        page.set_margin_bottom(12);
        page.set_margin_start(12);
        page.set_margin_end(12);

        let top = GtkBox::new(Orientation::Horizontal, 6);
        let back = Button::from_icon_name("go-previous-symbolic");
        back.add_css_class("flat");
        back.set_tooltip_text(Some("Back"));
        let view = self.clone();
        back.connect_clicked(move |_| view.show_list());
        top.append(&back);
        let heading = Label::new(Some(if entry.confirmed {
            "Memory Entry"
        } else {
            "Proposal"
        }));
        heading.add_css_class("title-4");
        top.append(&heading);
        page.append(&top);

        if let Some((target, read)) = entry.replaces
            && !entry.confirmed
        {
            self.append_current(&page, target, read);
        }

        let kinds = gtk4::DropDown::from_strings(&Kind::ALL.map(Kind::label));
        let selected = Kind::ALL.iter().position(|&k| k == entry.kind).unwrap_or(0);
        kinds.set_selected(selected as u32);
        kinds.set_halign(gtk4::Align::Start);
        page.append(&kinds);

        let text = gtk4::TextView::new();
        text.set_wrap_mode(gtk4::WrapMode::WordChar);
        text.add_css_class("card");
        text.set_top_margin(8);
        text.set_bottom_margin(8);
        text.set_left_margin(8);
        text.set_right_margin(8);
        text.set_size_request(-1, 120);
        text.buffer().set_text(&entry.body);
        page.append(&text);

        let info = if entry.confirmed {
            format!(
                "Revision {} · last change by {} · {}",
                entry.revision,
                author(&entry.author),
                time(entry.updated_at)
            )
        } else {
            format!(
                "Proposed by {} · {}",
                author(&entry.author),
                time(entry.updated_at)
            )
        };
        page.append(&dim_label(&info));

        if let Some(source) = &entry.source {
            page.append(&self.source_row(source));
        }
        page.append(&self.actions(&entry, &kinds, &text));
        if entry.confirmed {
            self.append_revisions(&page, entry.id);
        }
        self.show(&page);
    }

    /// The entry a proposed change replaces, as it is now, and a warning when
    /// it changed after the agent read it
    fn append_current(&self, page: &GtkBox, target: i64, read: i64) {
        let Ok(Some(current)) = self.store.with_db(|c| memory::get(c, target)) else {
            return;
        };
        page.append(&dim_label(&format!(
            "Now, at revision {}:",
            current.revision
        )));
        let now = Label::new(Some(&current.body));
        now.set_wrap(true);
        now.set_selectable(true);
        now.set_xalign(0.0);
        now.add_css_class("card");
        now.set_margin_bottom(4);
        page.append(&now);
        if current.revision != read {
            let warning = Label::new(Some(&format!(
                "The entry changed after the agent read it at revision {read}. Compare before you accept."
            )));
            warning.set_wrap(true);
            warning.set_xalign(0.0);
            warning.add_css_class("warning");
            page.append(&warning);
        }
        page.append(&dim_label("Proposed:"));
    }

    /// The source an entry rests on, opened from its own project, which may
    /// differ from the entry's
    fn source_row(&self, source: &str) -> GtkBox {
        let row = GtkBox::new(Orientation::Horizontal, 6);
        let found = source.parse::<Ref>().ok().and_then(|r| {
            let project = self.store.with_db(|c| context::project_of(c, r)).ok()??;
            Some((r, project))
        });
        let Some((found, project)) = found else {
            row.append(&dim_label(&format!("Source: {source}, deleted")));
            return row;
        };
        row.append(&dim_label(&format!("Source: {source}")));
        let open = Button::with_label("Open");
        open.add_css_class("flat");
        let (store, source) = (self.store.clone(), source.to_owned());
        open.connect_clicked(move |button| {
            let text =
                store.with_db(|c| context::read(c, &[project], found, None, 0, SOURCE_CHARS));
            match text {
                Ok(text) => show_text(button, &source, &text),
                Err(e) => show_error(button, "Source not opened", &e),
            }
        });
        row.append(&open);
        row
    }

    /// Reject and Accept for a proposal, Delete and Save for an entry
    fn actions(&self, entry: &Entry, kinds: &gtk4::DropDown, text: &gtk4::TextView) -> GtkBox {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.set_halign(gtk4::Align::End);
        let id = entry.id;
        let edited = {
            let (kinds, buffer) = (kinds.clone(), text.buffer());
            move || {
                let kind = Kind::ALL[kinds.selected() as usize % Kind::ALL.len()];
                let (start, end) = buffer.bounds();
                (kind, buffer.text(&start, &end, false).to_string())
            }
        };

        let (remove_label, keep_label) = if entry.confirmed {
            ("Delete", "Save")
        } else {
            ("Reject", "Accept")
        };
        let remove = Button::with_label(remove_label);
        remove.add_css_class("destructive-action");
        let view = self.clone();
        let confirmed = entry.confirmed;
        remove.connect_clicked(move |button| {
            if confirmed {
                view.confirm_delete(button, id);
            } else {
                view.write(button, "Proposal not rejected", |c| memory::delete(c, id));
                view.show_list();
            }
        });
        row.append(&remove);

        let keep = Button::with_label(keep_label);
        keep.add_css_class("suggested-action");
        let view = self.clone();
        keep.connect_clicked(move |button| {
            let (kind, body) = edited();
            if confirmed {
                if view.write(button, "Entry not saved", |c| {
                    memory::edit(c, id, kind, &body)
                }) {
                    view.show_card(id);
                }
            } else if view.write(button, "Proposal not accepted", |c| {
                memory::accept(c, id, kind, &body)
            }) {
                view.show_list();
            }
        });
        row.append(&keep);
        row
    }

    fn append_revisions(&self, page: &GtkBox, id: i64) {
        let revisions = self
            .store
            .with_db(|c| memory::revisions(c, id))
            .unwrap_or_else(|e| {
                tracing::error!("Failed to read revisions of memory:{id}: {e:#}");
                Vec::new()
            });
        if revisions.is_empty() {
            return;
        }
        let group = adw::PreferencesGroup::new();
        group.set_title("Earlier Revisions");
        for revision in revisions {
            let row = adw::ActionRow::new();
            row.set_use_markup(false);
            row.set_title(&format!(
                "Revision {} · {} · by {} · {}",
                revision.revision,
                revision.kind.label(),
                author(&revision.author),
                time(revision.changed_at)
            ));
            row.set_subtitle(&revision.body);
            group.add(&row);
        }
        page.append(&group);
    }

    /// Run a write; an error is shown over `widget`. True when it was written.
    fn write(
        &self,
        widget: &impl IsA<gtk4::Widget>,
        title: &str,
        change: impl FnOnce(&mut rusqlite::Connection) -> anyhow::Result<()>,
    ) -> bool {
        match self.store.with_db(change) {
            Ok(()) => true,
            Err(e) => {
                tracing::error!("{title}: {e:#}");
                show_error(widget, title, &e);
                false
            }
        }
    }

    fn confirm_delete(&self, button: &Button, id: i64) {
        let dialog = adw::MessageDialog::new(
            window_of(button).as_ref(),
            Some("Delete entry?"),
            Some("Agents will no longer find it. This cannot be undone."),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("delete", "Delete");
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        let (view, button) = (self.clone(), button.clone());
        dialog.connect_response(None, move |d, response| {
            d.close();
            if response == "delete"
                && view.write(&button, "Entry not deleted", |c| memory::delete(c, id))
            {
                view.show_list();
            }
        });
        dialog.present();
    }
}

fn dim_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("dim-label");
    label.set_wrap(true);
    label.set_xalign(0.0);
    label
}

/// How the user sees an author
fn author(author: &str) -> &str {
    if author == memory::USER {
        "you"
    } else {
        author
    }
}

/// Unix milliseconds as local time to the minute
fn time(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).map_or_else(String::new, |t| {
        t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string()
    })
}

/// A source as an agent reads it, in a dialog
fn show_text(widget: &impl IsA<gtk4::Widget>, title: &str, text: &str) {
    let view = gtk4::TextView::new();
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_wrap_mode(gtk4::WrapMode::WordChar);
    view.set_top_margin(8);
    view.set_bottom_margin(8);
    view.set_left_margin(12);
    view.set_right_margin(12);
    view.buffer().set_text(text);
    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vexpand(true)
        .child(&view)
        .build();

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&scroll));
    let dialog = adw::Dialog::new();
    dialog.set_title(title);
    dialog.set_content_width(500);
    dialog.set_content_height(400);
    dialog.set_child(Some(&toolbar));
    if let Some(window) = window_of(widget) {
        dialog.present(Some(&window));
    }
}
