// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Meetings View - Record, transcribe, and analyze meetings

use crate::core::audio::meet_recorder::{MeetingRecorder, convert_to_opus};
use crate::core::db;
use crate::core::meeting::{self, Meeting, MeetingStatus};
use crate::ui::store::Store;
use adw::prelude::*;
use anyhow::Context;
use gtk4::gio;
use gtk4::glib;
use gtk4::{
    Box as GtkBox, Button, Label, ListBox, Orientation, PolicyType, ScrolledWindow, SelectionMode,
};
use libadwaita as adw;
use libadwaita::prelude::MessageDialogExt;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::rc::Rc;

/// A paid request running for a meeting.
#[derive(Clone, Copy)]
enum Operation {
    Transcription,
    Analysis,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::Transcription => "Transcription",
            Self::Analysis => "Analysis",
        }
    }
}

/// Operations in progress by meeting ID. Rows are rebuilt from the database on every
/// refresh, so this outlives them and decides what their buttons offer.
#[derive(Clone, Default)]
struct Operations(Rc<RefCell<HashMap<i64, Operation>>>);

impl Operations {
    fn running(&self, meeting_id: i64) -> Option<Operation> {
        self.0.borrow().get(&meeting_id).copied()
    }

    /// Claim the meeting for `operation`, or `None` while another one runs on it.
    fn start(&self, meeting_id: i64, operation: Operation) -> Option<Running> {
        match self.0.borrow_mut().entry(meeting_id) {
            Entry::Occupied(_) => return None,
            Entry::Vacant(slot) => slot.insert(operation),
        };
        Some(Running {
            operations: self.clone(),
            meeting_id,
            operation,
        })
    }
}

/// A claimed meeting, released on drop.
struct Running {
    operations: Operations,
    meeting_id: i64,
    operation: Operation,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.operations.0.borrow_mut().remove(&self.meeting_id);
    }
}

/// The meeting list with what its rows need to act.
#[derive(Clone)]
struct MeetingList {
    container: GtkBox,
    store: Store,
    operations: Operations,
    /// Why a row button did nothing. The rows it belongs to go with the next rebuild.
    notice: Label,
}

/// Build the meetings view
pub fn build(store: Store, stack: &adw::ViewStack) -> GtkBox {
    let vbox = GtkBox::new(Orientation::Vertical, 0);
    vbox.set_vexpand(true);

    meeting::protect_storage();
    if let Err(e) = store.with_db(meeting::recover) {
        tracing::warn!("Failed to recover meetings: {e:#}");
    }

    let recorder: Rc<RefCell<Option<MeetingRecorder>>> = Rc::new(RefCell::new(None));
    let list = MeetingList {
        container: GtkBox::new(Orientation::Vertical, 0),
        store,
        operations: Operations::default(),
        notice: Label::new(None),
    };
    list.container.set_vexpand(true);
    list.notice.add_css_class("dim-label");
    list.notice.set_margin_start(12);
    list.notice.set_margin_end(12);
    list.notice.set_visible(false);

    let controls = build_controls(&recorder, &list);
    vbox.append(&controls);
    vbox.append(&list.notice);
    vbox.append(&list.container);

    list.rebuild();

    // Auto-refresh when view becomes visible
    let list_c = list.clone();
    stack.connect_visible_child_name_notify(move |s| {
        if s.visible_child_name().as_deref() == Some("meetings") {
            list_c.rebuild();
        }
    });
    let list_c = list.clone();
    list.store
        .connect_projects_changed(move || list_c.rebuild());

    vbox
}

/// Build recording controls (start/stop + mic toggle + status)
fn build_controls(recorder: &Rc<RefCell<Option<MeetingRecorder>>>, list: &MeetingList) -> GtkBox {
    let controls = GtkBox::new(Orientation::Vertical, 4);
    controls.set_margin_top(8);
    controls.set_margin_start(12);
    controls.set_margin_end(12);
    controls.set_margin_bottom(4);

    // Row: record button + mic toggle
    let row = GtkBox::new(Orientation::Horizontal, 8);

    let record_btn = Button::with_label("Start Recording");
    record_btn.add_css_class("suggested-action");
    record_btn.set_hexpand(true);

    let mic_toggle = adw::SwitchRow::new();
    mic_toggle.set_title("Microphone");
    mic_toggle.set_active(list.store.state().settings.meeting_record_mic);
    mic_toggle.set_width_request(140);

    // Persist mic toggle state to disk
    let store = list.store.clone();
    mic_toggle.connect_active_notify(move |row| {
        store.update(|s| s.settings.meeting_record_mic = row.is_active());
    });

    // AdwSwitchRow can only be placed into a GtkListBox
    let mic_list = ListBox::new();
    mic_list.set_selection_mode(SelectionMode::None);
    mic_list.add_css_class("boxed-list");
    mic_list.append(&mic_toggle);

    row.append(&record_btn);
    row.append(&mic_list);
    controls.append(&row);

    // Status label (timer / status messages)
    let status_label = Label::new(None);
    status_label.add_css_class("dim-label");
    status_label.set_visible(false);
    controls.append(&status_label);

    // Timer source ID for cleanup
    let timer_id: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));

    // Record button handler
    let recorder_c = recorder.clone();
    let status_c = status_label.clone();
    let mic_c = mic_toggle.clone();
    let timer_id_c = timer_id.clone();
    let list_c = list.clone();

    record_btn.connect_clicked(move |btn| {
        let is_recording = recorder_c.borrow().is_some();

        if is_recording {
            // Stop recording
            let stopped = recorder_c
                .borrow_mut()
                .take()
                .map(|mut r| list_c.store.with_db(|c| r.stop(c)));

            // Stop timer
            if let Some(id) = timer_id_c.borrow_mut().take() {
                id.remove();
            }

            btn.set_label("Start Recording");
            btn.remove_css_class("destructive-action");
            btn.add_css_class("suggested-action");
            mic_c.set_sensitive(true);

            match stopped {
                Some(Ok(m)) => {
                    let saved = format!(
                        "{} ({})",
                        m.title,
                        meeting::format_duration(m.duration_secs)
                    );
                    status_c.set_text(&match &m.last_error {
                        Some(problem) => format!("⚠️ Saved with problems: {saved}: {problem}"),
                        None => format!("✅ Saved: {saved}"),
                    });

                    // Create OPUS copies in background, the WAVs stay for transcription.
                    // Set Converting status to block Transcribe button during conversion
                    list_c.update(m.id, |meta| meta.status = MeetingStatus::Converting);

                    let (id, dir, database) = (m.id, m.audio_dir(), list_c.store.database());
                    let list_cc = list_c.clone();
                    glib::spawn_future_local(async move {
                        let task = gio::spawn_blocking(move || {
                            convert_to_opus(&dir);
                            // Without a converter the WAVs stay, and the meeting is complete anyway.
                            meeting::update(&mut db::open(&database)?, id, |m| {
                                m.status = MeetingStatus::Completed;
                            })
                        })
                        .await;
                        match task {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => tracing::error!("Failed to complete meeting {id}: {e:#}"),
                            Err(_) => tracing::error!("Conversion task failed for meeting {id}"),
                        }
                        list_cc.rebuild();
                    });
                }
                Some(Err(e)) => status_c.set_text(&format!("❌ Recording not saved: {e:#}")),
                None => status_c.set_text("✅ Recording stopped"),
            }

            list_c.rebuild();
        } else {
            // Start recording
            let (project, record_mic) = (list_c.store.project(), mic_c.is_active());
            match list_c
                .store
                .with_db(|c| MeetingRecorder::start(c, project, record_mic))
            {
                Ok(rec) => {
                    *recorder_c.borrow_mut() = Some(rec);
                    btn.set_label("Stop Recording");
                    btn.remove_css_class("suggested-action");
                    btn.add_css_class("destructive-action");
                    mic_c.set_sensitive(false);
                    status_c.set_text("🔴 Recording: 0m 00s");
                    status_c.set_visible(true);

                    // Start timer
                    let recorder_cc = recorder_c.clone();
                    let status_cc = status_c.clone();
                    let id =
                        glib::timeout_add_local(std::time::Duration::from_secs(1), move || {
                            let (elapsed, failed) = recorder_cc
                                .borrow_mut()
                                .as_mut()
                                .map_or((0, false), |r| (r.elapsed_secs(), r.capture_failed()));
                            let duration = meeting::format_duration(elapsed);
                            status_cc.set_text(&if failed {
                                format!("⚠️ System audio capture stopped: {duration}")
                            } else {
                                format!("🔴 Recording: {duration}")
                            });
                            glib::ControlFlow::Continue
                        });
                    *timer_id_c.borrow_mut() = Some(id);
                }
                Err(e) => {
                    status_c.set_text(&format!("❌ {e:#}"));
                    status_c.set_visible(true);
                }
            }
        }
    });
    controls
}

impl MeetingList {
    fn show_notice(&self, text: &str) {
        self.notice.set_text(text);
        self.notice.set_visible(true);
    }

    /// Change a meeting on the main thread. A failure is logged; the list shows
    /// the meeting as it is.
    fn update(&self, id: i64, change: impl FnOnce(&mut Meeting)) {
        if let Err(e) = self.store.with_db(|c| meeting::update(c, id, change)) {
            tracing::error!("Failed to update meeting {id}: {e:#}");
        }
    }

    /// Rebuild the rows from the database and the running operations.
    fn rebuild(&self) {
        self.notice.set_visible(false);
        let container = &self.container;
        while let Some(child) = container.first_child() {
            container.remove(&child);
        }

        let project = self.store.project();
        let meetings = self
            .store
            .with_db(|c| meeting::list(c, project))
            .unwrap_or_else(|e| {
                self.show_notice(&format!("Meetings are unavailable: {e:#}"));
                Vec::new()
            });
        let content: gtk4::Widget = if meetings.is_empty() {
            let status = adw::StatusPage::new();
            status.set_icon_name(Some("media-record-symbolic"));
            status.set_title("No Meetings Yet");
            status.set_description(Some("Start a recording to capture meeting audio"));
            status.upcast()
        } else {
            let list = ListBox::new();
            list.set_selection_mode(SelectionMode::None);
            list.add_css_class("boxed-list");
            list.set_margin_top(8);
            list.set_margin_bottom(12);
            list.set_margin_start(12);
            list.set_margin_end(12);
            for meeting in &meetings {
                list.append(&self.row(meeting));
            }
            list.upcast()
        };

        let scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .child(&content)
            .build();
        container.append(&scroll);
    }

    /// Title, status line and the actions the meeting's status allows
    fn row(&self, meeting: &Meeting) -> adw::ActionRow {
        let row = adw::ActionRow::new();
        row.set_title(&meeting.title);

        let status_icon = match meeting.status {
            MeetingStatus::Completed => "📁",
            MeetingStatus::Converting => "🔄",
            MeetingStatus::Transcribing => "⏳",
            MeetingStatus::Transcribed => "📝",
            MeetingStatus::Analyzed => "✅",
            MeetingStatus::Recording => "🔴",
        };
        let mic_text = if meeting.has_mic { " 🎤" } else { "" };
        let problem = meeting
            .last_error
            .as_deref()
            .map_or(String::new(), |e| format!("\n⚠️ {e}"));
        // Provider error text is not Pango markup.
        row.set_use_markup(false);
        row.set_subtitle(&format!(
            "{} {} • {}{} • {}{}",
            status_icon,
            meeting.status,
            meeting::format_duration(meeting.duration_secs),
            mic_text,
            meeting.started_at_display(),
            problem
        ));

        row.add_suffix(&self.actions(meeting));
        row
    }

    /// Play | Transcribe → Analyze → View | Delete, by status
    fn actions(&self, meeting: &Meeting) -> GtkBox {
        let actions = GtkBox::new(Orientation::Horizontal, 4);
        actions.set_valign(gtk4::Align::Center);
        let running = self.operations.running(meeting.id);

        if meeting.status != MeetingStatus::Recording {
            actions.append(&play_button(meeting.audio_dir()));
        }
        match meeting.status {
            MeetingStatus::Completed => {
                let button = operation_button("document-edit-symbolic", "Transcribe", running);
                let (list, id) = (self.clone(), meeting.id);
                button.connect_clicked(move |_| list.transcribe(id));
                actions.append(&button);
            }
            MeetingStatus::Transcribed => {
                let button = operation_button("starred-symbolic", "Analyze with AI", running);
                let (list, id) = (self.clone(), meeting.id);
                button.connect_clicked(move |_| list.analyze(id));
                actions.append(&button);
            }
            _ => {}
        }
        if matches!(
            meeting.status,
            MeetingStatus::Transcribed | MeetingStatus::Analyzed
        ) {
            actions.append(&self.view_button(meeting));
        }

        // Recording, conversion and running operations still write to the meeting directory.
        let busy = running.is_some()
            || matches!(
                meeting.status,
                MeetingStatus::Recording | MeetingStatus::Converting | MeetingStatus::Transcribing
            );
        if !busy {
            let button = Button::from_icon_name("user-trash-symbolic");
            button.set_tooltip_text(Some("Delete meeting"));
            button.add_css_class("flat");
            button.set_valign(gtk4::Align::Center);
            let (list, id) = (self.clone(), meeting.id);
            button.connect_clicked(move |button| list.confirm_delete(button, id));
            actions.append(&button);
        }
        actions
    }

    fn transcribe(&self, meeting_id: i64) {
        let (provider, key, model) = {
            let settings = &self.store.state().settings;
            let stt = settings.active_stt();
            (
                settings.stt_provider,
                stt.api_key.clone(),
                stt.model.clone(),
            )
        };
        if key.is_empty() {
            return self.show_notice("Set STT API key in Settings first");
        }
        let Some(running) = self.operations.start(meeting_id, Operation::Transcription) else {
            return;
        };

        self.update(meeting_id, |m| {
            m.status = MeetingStatus::Transcribing;
            m.last_error = None;
        });
        let (database, list) = (self.store.database(), self.clone());
        self.run(
            running,
            move || {
                meeting::transcribe(
                    &mut db::open(&database)?,
                    meeting_id,
                    provider,
                    &key,
                    &model,
                )
            },
            move |failure| {
                if let Some(failure) = failure {
                    list.update(meeting_id, |m| {
                        m.status = MeetingStatus::Completed;
                        m.last_error = Some(failure);
                    });
                }
            },
        );
    }

    fn analyze(&self, meeting_id: i64) {
        let route = self.store.state().settings.chat_route(false);
        if let Some(missing) = route.missing() {
            return self.show_notice(missing);
        }
        let Some(running) = self.operations.start(meeting_id, Operation::Analysis) else {
            return;
        };

        let (database, list) = (self.store.database(), self.clone());
        self.run(
            running,
            move || meeting::analyze(&mut db::open(&database)?, meeting_id, &route),
            move |failure| list.update(meeting_id, |m| m.last_error = failure),
        );
    }

    /// Run `work` for the claimed meeting on a worker thread. `done` gets the
    /// failure, if any, before the claim ends and the list shows the result.
    fn run<T: Send + 'static>(
        &self,
        running: Running,
        work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
        done: impl FnOnce(Option<String>) + 'static,
    ) {
        let list = self.clone();
        glib::spawn_future_local(async move {
            let operation = running.operation.label();
            let failure = match gio::spawn_blocking(work).await {
                Ok(Ok(_)) => None,
                Ok(Err(e)) => Some(format!("{e:#}")),
                Err(e) => {
                    tracing::error!("{operation} task panicked: {e:?}");
                    Some(format!("{operation} task failed"))
                }
            };
            if let Some(failure) = &failure {
                tracing::error!("{operation} failed for {}: {failure}", running.meeting_id);
            }
            done(failure);
            drop(running);
            list.rebuild();
        });
        self.rebuild();
    }

    fn confirm_delete(&self, button: &Button, meeting_id: i64) {
        let dialog = adw::MessageDialog::new(
            button
                .root()
                .and_then(|r| r.downcast::<gtk4::Window>().ok())
                .as_ref(),
            Some("Delete meeting recording?"),
            Some("This will delete the audio, transcript, and analysis. This cannot be undone."),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("delete", "Delete");
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));

        let list = self.clone();
        dialog.connect_response(None, move |dialog, response| {
            if response == "delete" {
                if let Err(e) = list.store.with_db(|c| meeting::delete(c, meeting_id)) {
                    tracing::error!("Failed to delete meeting: {e:#}");
                }
                list.rebuild();
            }
            dialog.close();
        });
        dialog.present();
    }

    /// Shows the transcript, with the analysis above it once there is one.
    fn view_button(&self, meeting: &Meeting) -> Button {
        let button = Button::from_icon_name("document-open-symbolic");
        button.set_tooltip_text(Some("View transcript"));
        button.add_css_class("flat");
        button.set_valign(gtk4::Align::Center);

        let (store, id, title) = (self.store.clone(), meeting.id, meeting.title.clone());
        button.connect_clicked(move |button| {
            let window = button
                .root()
                .and_then(|r| r.downcast::<gtk4::Window>().ok());
            let text =
                store.with_db(|c| Ok((meeting::transcript(c, id)?, meeting::analysis(c, id)?)));
            let content = match text {
                Ok((transcript, Some(analysis))) => format!(
                    "=== AI Analysis ===\n\n{analysis}\n\n=== Transcript ===\n\n{transcript}"
                ),
                Ok((transcript, None)) => transcript,
                Err(e) => format!("Failed to read the meeting: {e:#}"),
            };
            show_transcript_dialog(window.as_ref(), &title, &content);
        });
        button
    }
}

fn play_button(audio_dir: std::path::PathBuf) -> Button {
    let button = Button::from_icon_name("media-playback-start-symbolic");
    button.set_tooltip_text(Some("Play recording"));
    button.add_css_class("flat");
    button.set_valign(gtk4::Align::Center);
    button.connect_clicked(move |_| {
        if let Some(path) = meeting::find_playback_file(&audio_dir)
            && let Err(e) = open_with_system(&path)
        {
            tracing::error!("Failed to open audio: {e:#}");
        }
    });
    button
}

/// A row button that starts an operation. While one runs on the meeting, it shows
/// that and stays inactive.
fn operation_button(icon: &str, tooltip: &str, running: Option<Operation>) -> Button {
    let button = Button::from_icon_name(icon);
    button.add_css_class("flat");
    button.set_valign(gtk4::Align::Center);
    match running {
        Some(operation) => {
            button.set_sensitive(false);
            button.set_tooltip_text(Some(&format!("{} in progress", operation.label())));
        }
        None => button.set_tooltip_text(Some(tooltip)),
    }
    button
}

/// Open audio file with the system's default player
fn open_with_system(path: &std::path::Path) -> anyhow::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("xdg-open failed")?;
    Ok(())
}

/// Show a dialog with transcript/analysis content (rendered as markdown)
fn show_transcript_dialog(parent: Option<&gtk4::Window>, title: &str, content: &str) {
    use super::chat::markdown;

    let dialog = adw::Dialog::new();
    dialog.set_title(title);
    dialog.set_content_width(500);
    dialog.set_content_height(400);

    let toolbar_view = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    toolbar_view.add_top_bar(&header);

    let tag_table = markdown::create_tag_table();
    let buffer = gtk4::TextBuffer::new(Some(&tag_table));

    let text_view = gtk4::TextView::with_buffer(&buffer);
    text_view.set_editable(false);
    text_view.set_cursor_visible(false);
    text_view.set_wrap_mode(gtk4::WrapMode::WordChar);
    markdown::MarkdownView::new(&text_view).render(content);
    text_view.set_margin_top(8);
    text_view.set_margin_bottom(8);
    text_view.set_margin_start(12);
    text_view.set_margin_end(12);

    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .vexpand(true)
        .child(&text_view)
        .build();

    toolbar_view.set_content(Some(&scroll));
    dialog.set_child(Some(&toolbar_view));

    if let Some(w) = parent {
        dialog.present(Some(w));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_meeting_runs_one_operation_at_a_time() {
        let operations = Operations::default();

        let running = operations.start(1, Operation::Analysis);
        assert!(running.is_some());
        assert!(operations.start(1, Operation::Analysis).is_none());
        assert!(operations.start(1, Operation::Transcription).is_none());
        assert!(operations.start(2, Operation::Analysis).is_some());
        assert!(matches!(operations.running(1), Some(Operation::Analysis)));

        drop(running);
        assert!(operations.running(1).is_none());
        assert!(operations.start(1, Operation::Analysis).is_some());
    }
}
