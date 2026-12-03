// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Chat-integrated Live Assistant controls.

use super::messaging::Attachment;
use super::status::StatusBar;
use super::task::ChatScope;
use super::transcript::Transcript;
use crate::core::api::{ChatOptions, LlmClient, WhisperClient};
use crate::core::audio::{AudioRecorder, ListenRecorder, VadConfig, analyze_audio_file};
use crate::core::live::{
    Action, Chunk, Event, Heard, LIVE_SYSTEM_PROMPT, LiveRequestRange, LiveScheduler,
    live_transcript_message,
};
use crate::core::state::{AiProvider, AppState, ImageData, Message, Role};
use crate::core::utils;
use crate::ui::store::Store;
use anyhow::Context;
use chrono::Utc;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Button, Label};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

const LIVE_CONTEXT_MESSAGES: usize = 8;

/// The widgets and shared state Live works with
#[derive(Clone)]
pub(super) struct LiveContext {
    pub store: Store,
    pub transcript: Transcript,
    pub status: StatusBar,
    pub transcript_label: Label,
    pub attachment: Attachment,
    pub audio_btn: Button,
    pub listen_btn: Button,
    pub live_btn: Button,
    pub recorder: Rc<RefCell<AudioRecorder>>,
    pub listener: Rc<RefCell<ListenRecorder>>,
}

/// Executes what [`LiveScheduler`] decides: owns the recorder, the chunk timers and
/// the STT and LLM requests, and reports their results back as events.
#[derive(Clone)]
pub(super) struct LiveController {
    ui: LiveContext,
    scheduler: Rc<RefCell<LiveScheduler>>,
    recorder: Rc<RefCell<Option<ListenRecorder>>>,
}

impl LiveController {
    pub fn new(ui: LiveContext) -> Self {
        Self {
            ui,
            scheduler: Rc::default(),
            recorder: Rc::default(),
        }
    }

    pub fn toggle(&self) {
        if self.scheduler.borrow().is_active() {
            self.dispatch(Event::Stop);
        } else {
            self.start();
        }
    }

    pub fn answer_now(&self) {
        self.dispatch(Event::AnswerNow);
    }

    fn start(&self) {
        let ui = &self.ui;
        if ui.recorder.borrow().is_recording() || ui.listener.borrow().is_listening() {
            ui.status.error("Stop current audio capture before Live");
            return;
        }
        let chunk_secs = {
            let state = ui.store.state();
            if state.settings.active_stt().api_key.is_empty() {
                ui.status.error("Set STT API key in Settings");
                return;
            }
            if let Some(missing) = state.settings.chat_route(false).missing() {
                ui.status.error(missing);
                return;
            }
            state.settings.effective_live_chunk_secs()
        };
        self.set_buttons(true);
        self.dispatch(Event::Start { chunk_secs });
    }

    /// Run `event` and every event its actions report at once, each to completion.
    /// The scheduler borrow ends before any action runs.
    fn dispatch(&self, event: Event) {
        let mut events = VecDeque::from([event]);
        while let Some(event) = events.pop_front() {
            let auto_answer = self.ui.store.state().settings.live_auto_suggest;
            let actions = self
                .scheduler
                .borrow_mut()
                .handle(event, Utc::now(), auto_answer);
            for action in actions {
                events.extend(self.execute(action));
            }
        }
    }

    fn execute(&self, action: Action) -> Option<Event> {
        match action {
            Action::Record {
                finished,
                next,
                secs,
            } => return self.record(finished, next, secs),
            Action::Ask {
                run,
                range,
                transcript,
            } => return self.ask(run, range, transcript),
            Action::Show { request, reply } => self.show(request, reply),
            Action::Preview(text) => self.preview(&text),
            Action::Status(text) => self.ui.status.activity(text),
            Action::Error(error) => self.ui.status.error(&error),
            Action::Stopped => self.stopped(),
        }
        None
    }

    fn record(&self, finished: Option<Chunk>, next: Chunk, secs: u64) -> Option<Event> {
        let audio = finished.map(|chunk| (chunk, stop_recorder(self.recorder.take())));
        if let Err(e) = self.start_recorder(next, secs) {
            self.ui.status.error(&format!("{e:#}"));
            if let Some((_, Ok(path))) = audio {
                let _ = fs::remove_file(path);
            }
            return Some(Event::Stop);
        }
        let (chunk, audio) = audio?;
        match audio {
            Ok(path) => {
                self.transcribe(chunk, path);
                None
            }
            Err(e) => {
                let what = if chunk.answer_now {
                    "Live flush skipped"
                } else {
                    "Live chunk skipped"
                };
                let heard = Heard::Failed(format!("{what}: {e:#}"));
                Some(Event::Transcribed { chunk, heard })
            }
        }
    }

    fn start_recorder(&self, chunk: Chunk, secs: u64) -> anyhow::Result<()> {
        let path = utils::temp_path("live_chunk", "wav").context("Live setup failed")?;
        let mut recorder = ListenRecorder::new();
        recorder.start(path).context("Live capture failed")?;
        *self.recorder.borrow_mut() = Some(recorder);

        let this = self.clone();
        glib::timeout_add_local_once(Duration::from_secs(secs), move || {
            this.dispatch(Event::ChunkEnded {
                run: chunk.run,
                seq: chunk.seq,
            });
        });
        Ok(())
    }

    fn transcribe(&self, chunk: Chunk, audio: PathBuf) {
        let (provider, key, model) = {
            let state = self.ui.store.state();
            let stt = state.settings.active_stt();
            (
                state.settings.stt_provider,
                stt.api_key.clone(),
                stt.model.clone(),
            )
        };
        self.ui.status.activity("Live · transcribing");

        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let result = if analyze_audio_file(&audio, &VadConfig::default())
                    .is_some_and(|vad| !vad.has_speech)
                {
                    Ok(String::new())
                } else {
                    WhisperClient::new(provider, &key, &model).transcribe(&audio)
                };
                let _ = fs::remove_file(&audio);
                result
            })
            .await;

            let heard = match result {
                Ok(Ok(text)) if text.trim().is_empty() => Heard::Silence,
                Ok(Ok(text)) => Heard::Speech(text),
                Ok(Err(e)) => Heard::Failed(format!("Live STT failed: {e:#}")),
                Err(e) => Heard::Failed(format!("Live STT task failed: {e:?}")),
            };
            this.dispatch(Event::Transcribed { chunk, heard });
        });
    }

    fn ask(&self, run: u64, range: LiveRequestRange, transcript: String) -> Option<Event> {
        let ui = &self.ui;
        let (route, system_prompt, mut messages, cache_up_to_message, scope) = {
            let (state, chat) = (ui.store.state(), ui.store.session());
            // Only images that reach the request choose the model. The image model applies
            // to a text-only main model, so the main provider's context decides.
            let has_images = ui.attachment.image.borrow().is_some()
                || live_context(&chat.current_messages, state.settings.provider)
                    .iter()
                    .any(|m| m.image.is_some());
            let route = state.settings.chat_route(has_images);
            let messages = live_context(&chat.current_messages, route.provider).to_vec();
            let cache_up_to_message = (route.provider == AiProvider::Anthropic)
                .then(|| last_anthropic_message_index(&messages))
                .flatten();
            (
                route,
                live_system_prompt(&state),
                messages,
                cache_up_to_message,
                ChatScope::current(&chat),
            )
        };

        let image_notice = route.image_notice();
        if let Some(missing) = route.missing() {
            let hint = image_notice.map_or(String::new(), |notice| format!(", {notice}"));
            let error = format!("{missing}{hint}");
            return Some(Event::AnswerFailed { run, range, error });
        }

        let request = live_transcript_message(transcript, ui.attachment.image.borrow().clone());
        messages.push(request.clone());
        let options = ChatOptions {
            anthropic_cache: route.provider == AiProvider::Anthropic,
            cache_up_to_message,
            anthropic_low_effort: true,
            ..ChatOptions::default()
        };

        ui.status.activity(&match image_notice {
            Some(notice) => format!("Live · thinking, {notice}"),
            None => "Live · thinking".to_string(),
        });
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                LlmClient::for_route(&route).chat_with_options(&messages, &system_prompt, options)
            })
            .await;

            let event = match result {
                Ok(Ok(reply)) => Event::Answered {
                    run,
                    range,
                    request,
                    reply,
                    chat_open: scope.is_open(&this.ui.store.session()),
                },
                Ok(Err(e)) => Event::AnswerFailed {
                    run,
                    range,
                    error: format!("Live LLM failed: {e:#}"),
                },
                Err(e) => Event::AnswerFailed {
                    run,
                    range,
                    error: format!("Live LLM task failed: {e:?}"),
                },
            };
            this.dispatch(event);
        });
        None
    }

    fn show(&self, request: Message, reply: String) {
        let ui = &self.ui;
        if clear_answered_image(
            &mut ui.attachment.image.borrow_mut(),
            request.image.as_ref(),
        ) {
            ui.attachment.sync();
        }
        ui.store.session_mut().current_messages.extend([
            request,
            Message {
                role: Role::Assistant,
                content: reply,
                image: None,
            },
        ]);
        ui.transcript.update(&ui.store.session());
    }

    fn preview(&self, text: &str) {
        if !self.ui.store.state().settings.live_debug_transcript {
            return;
        }
        let label = &self.ui.transcript_label;
        label.set_text(&format!("Live transcript:\n{text}"));
        label.set_visible(!text.is_empty());
    }

    fn stopped(&self) {
        if let Ok(path) = stop_recorder(self.recorder.take()) {
            let _ = fs::remove_file(path);
        }
        self.set_buttons(false);
        self.ui.transcript_label.set_visible(false);
    }

    fn set_buttons(&self, active: bool) {
        let ui = &self.ui;
        if active {
            ui.live_btn.add_css_class("recording");
            ui.status
                .start_activity("Live · listening", &ui.live_btn, true);
        } else {
            ui.live_btn.remove_css_class("recording");
            ui.status.stop_activity(&ui.live_btn);
        }
        ui.audio_btn.set_sensitive(!active);
        ui.listen_btn.set_sensitive(!active);
    }
}

fn stop_recorder(recorder: Option<ListenRecorder>) -> anyhow::Result<PathBuf> {
    recorder
        .context("no recorder")
        .and_then(|mut recorder| recorder.stop())
}

/// Later requests must not resend an answered screenshot. One attached while the
/// request was running was not sent yet, so it stays. Returns true if cleared.
fn clear_answered_image(attached: &mut Option<ImageData>, sent: Option<&ImageData>) -> bool {
    let answered = sent.is_some() && attached.as_ref() == sent;
    if answered {
        *attached = None;
    }
    answered
}

fn live_system_prompt(state: &AppState) -> String {
    let active_prompt = state.active_prompt();
    if active_prompt.trim().is_empty() {
        LIVE_SYSTEM_PROMPT.to_string()
    } else {
        format!("{}\n\n{}", LIVE_SYSTEM_PROMPT, active_prompt)
    }
}

fn live_context(messages: &[Message], provider: AiProvider) -> &[Message] {
    if provider == AiProvider::Anthropic {
        return messages;
    }

    &messages[messages.len().saturating_sub(LIVE_CONTEXT_MESSAGES)..]
}

fn last_anthropic_message_index(messages: &[Message]) -> Option<usize> {
    messages
        .iter()
        .filter(|msg| msg.role != Role::System)
        .enumerate()
        .last()
        .map(|(idx, _)| idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: Role) -> Message {
        Message {
            role,
            content: String::new(),
            image: None,
        }
    }

    #[test]
    fn only_the_answered_screenshot_is_cleared() {
        let image = |data: &str| ImageData {
            base64_data: data.to_string(),
            mime_type: "image/png".to_string(),
        };

        let mut same = Some(image("a"));
        assert!(clear_answered_image(&mut same, Some(&image("a"))));
        assert!(same.is_none());

        let mut newer = Some(image("b"));
        assert!(!clear_answered_image(&mut newer, Some(&image("a"))));
        assert_eq!(newer, Some(image("b")));

        let mut attached_after_text_request = Some(image("b"));
        assert!(!clear_answered_image(
            &mut attached_after_text_request,
            None
        ));
        assert!(attached_after_text_request.is_some());
    }

    #[test]
    fn screenshot_leaves_the_context_after_eight_messages() {
        let mut messages = vec![message(Role::Assistant); LIVE_CONTEXT_MESSAGES];
        messages[0].image = Some(ImageData {
            base64_data: "a".to_string(),
            mime_type: "image/png".to_string(),
        });
        let has_image = |messages: &[Message], provider| {
            live_context(messages, provider)
                .iter()
                .any(|m| m.image.is_some())
        };

        assert!(has_image(&messages, AiProvider::Groq));
        messages.push(message(Role::User));
        assert!(!has_image(&messages, AiProvider::Groq));
        assert!(has_image(&messages, AiProvider::Anthropic));
    }

    #[test]
    fn anthropic_cache_index_ignores_system_messages() {
        let messages = vec![
            message(Role::System),
            message(Role::User),
            message(Role::Assistant),
        ];

        assert_eq!(last_anthropic_message_index(&messages), Some(1));
    }

    #[test]
    fn anthropic_cache_index_is_none_without_chat_messages() {
        let messages = vec![message(Role::System)];

        assert_eq!(last_anthropic_message_index(&messages), None);
    }
}
