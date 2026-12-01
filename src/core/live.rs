// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Live Assistant: the transcript model and the scheduler that decides when to
//! record, transcribe and answer.

use crate::core::state::{Message, Role};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const NO_SUGGESTION: &str = "NO_SUGGESTION";
const MAX_PENDING_CHUNKS: u64 = 6;

pub const LIVE_SYSTEM_PROMPT: &str = r#"You are Live Assistant, helping the user during a live meeting.

Use the latest live transcript as context. Respond only when it clearly contains a direct question, concern, decision point, or technical topic where the user likely needs a concise answer.

When you respond, write what the user can say out loud: first person, conversational, and usually 1-3 short sentences. Do not use long checklists unless the question explicitly asks for structure.

If there is no clearly useful answer to give, return exactly:
NO_SUGGESTION"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveRequestRange {
    pub from_seq: u64,
    pub to_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub seq: u64,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub text: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct LiveTranscriptBuffer {
    segments: Vec<TranscriptSegment>,
}

impl LiveTranscriptBuffer {
    pub fn append(&mut self, segment: TranscriptSegment) {
        if segment.text.trim().is_empty() || self.segments.iter().any(|s| s.seq == segment.seq) {
            return;
        }
        self.segments.push(segment);
        self.segments.sort_by_key(|s| s.seq);
    }

    pub fn max_seq(&self) -> u64 {
        self.segments.iter().map(|s| s.seq).max().unwrap_or(0)
    }

    pub fn pending_range_after(&self, last_evaluated_seq: u64) -> Option<LiveRequestRange> {
        let from_seq = self
            .segments
            .iter()
            .find(|s| s.seq > last_evaluated_seq)
            .map(|s| s.seq)?;
        Some(LiveRequestRange {
            from_seq,
            to_seq: self.max_seq(),
        })
    }

    pub fn compact_text(&self, range: LiveRequestRange) -> String {
        self.segments
            .iter()
            .filter(|s| s.seq >= range.from_seq && s.seq <= range.to_seq)
            .map(|s| s.text.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn latest_lines(&self, limit: usize) -> String {
        let mut lines = self
            .segments
            .iter()
            .rev()
            .take(limit)
            .map(|s| format!("[{}] {}", s.seq, s.text.trim()))
            .collect::<Vec<_>>();
        lines.reverse();
        lines.join("\n")
    }
}

#[derive(Debug, Default, Clone)]
pub struct LiveSession {
    pub transcript: LiveTranscriptBuffer,
    pub last_evaluated_seq: u64,
    pub in_flight: Option<LiveRequestRange>,
    pub pending_utterance: Vec<String>,
    pub pending_from_seq: Option<u64>,
    pub pending_to_seq: Option<u64>,
    pub pending_started_at: Option<DateTime<Utc>>,
    pub pending_ended_at: Option<DateTime<Utc>>,
}

impl LiveSession {
    pub fn append_to_pending(
        &mut self,
        seq: u64,
        ts_start: DateTime<Utc>,
        ts_end: DateTime<Utc>,
        text: &str,
    ) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if self.pending_from_seq.is_none() {
            self.pending_from_seq = Some(seq);
            self.pending_started_at = Some(ts_start);
        }
        self.pending_to_seq = Some(seq);
        self.pending_ended_at = Some(ts_end);
        self.pending_utterance.push(text.to_string());
    }

    pub fn has_pending(&self) -> bool {
        self.pending_utterance.iter().any(|s| !s.trim().is_empty())
    }

    pub fn pending_span(&self) -> Option<u64> {
        let from_seq = self.pending_from_seq?;
        let to_seq = self.pending_to_seq?;
        Some(to_seq.saturating_sub(from_seq) + 1)
    }

    pub fn take_pending_segment(&mut self, closing_seq: u64) -> Option<TranscriptSegment> {
        if self.pending_utterance.is_empty() {
            return None;
        }

        let text = normalize_utterance(&self.pending_utterance);
        let started_at = self.pending_started_at;
        let ended_at = self.pending_ended_at.unwrap_or_else(Utc::now);
        self.clear_pending();

        if text.is_empty() {
            return None;
        }

        Some(TranscriptSegment {
            seq: closing_seq,
            started_at: started_at?,
            ended_at,
            text,
        })
    }

    fn clear_pending(&mut self) {
        self.pending_utterance.clear();
        self.pending_from_seq = None;
        self.pending_to_seq = None;
        self.pending_started_at = None;
        self.pending_ended_at = None;
    }

    pub fn pending_range(&self) -> Option<LiveRequestRange> {
        let range = self
            .transcript
            .pending_range_after(self.last_evaluated_seq)?;
        if self.in_flight.is_some_and(|in_flight| in_flight == range) {
            return None;
        }
        Some(range)
    }

    pub fn mark_evaluated(&mut self, range: LiveRequestRange) {
        self.last_evaluated_seq = self.last_evaluated_seq.max(range.to_seq);
        if self.in_flight == Some(range) {
            self.in_flight = None;
        }
    }

    /// The last closed segments and the open utterance, for the debug preview
    pub fn preview(&self) -> String {
        let mut lines = Vec::new();
        let closed = self.transcript.latest_lines(3);
        if !closed.is_empty() {
            lines.push(closed);
        }
        if self.has_pending() {
            lines.push(format!(
                "pending [{}-{}]: {}",
                self.pending_from_seq.unwrap_or(0),
                self.pending_to_seq.unwrap_or(0),
                normalize_utterance(&self.pending_utterance)
            ));
        }
        lines.join("\n")
    }
}

/// Releases chunk results in recording order. STT requests finish in any order, and a
/// chunk applied early would put its words before the ones spoken earlier.
#[derive(Debug)]
pub struct ChunkQueue<T> {
    next_seq: u64,
    ready: BTreeMap<u64, T>,
}

impl<T> ChunkQueue<T> {
    pub fn new(first_seq: u64) -> Self {
        Self {
            next_seq: first_seq,
            ready: BTreeMap::new(),
        }
    }

    /// Store the result for `seq` and return every result that is now in order.
    /// Each seq must be pushed once, a skipped chunk too, or the ones after it wait.
    pub fn push(&mut self, seq: u64, item: T) -> Vec<T> {
        if seq >= self.next_seq {
            self.ready.insert(seq, item);
        }
        let mut released = Vec::new();
        while let Some(item) = self.ready.remove(&self.next_seq) {
            released.push(item);
            self.next_seq += 1;
        }
        released
    }
}

impl<T> Default for ChunkQueue<T> {
    fn default() -> Self {
        Self::new(1)
    }
}

/// One recording, numbered from 1 within a run
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    /// The Start that recorded it. Results from an earlier run are dropped.
    pub run: u64,
    pub seq: u64,
    pub started_at: DateTime<Utc>,
    /// Ended early by Answer now, which answers once this chunk is applied
    pub answer_now: bool,
}

/// What transcription found in a chunk
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    Silence,
    Speech(String),
    /// Capture or STT failed, with the message to show
    Failed(String),
}

/// Something that happened to Live, reported by the UI
#[derive(Debug)]
pub enum Event {
    Start {
        chunk_secs: u64,
    },
    Stop,
    /// The timer of a chunk ran out
    ChunkEnded {
        run: u64,
        seq: u64,
    },
    AnswerNow,
    Transcribed {
        chunk: Chunk,
        heard: Heard,
    },
    Answered {
        run: u64,
        range: LiveRequestRange,
        request: Message,
        reply: String,
        /// The chat the request came from is still open
        chat_open: bool,
    },
    AnswerFailed {
        run: u64,
        range: LiveRequestRange,
        error: String,
    },
}

/// What the UI does in response, in order
#[derive(Debug)]
pub enum Action {
    /// Stop recording `finished` and transcribe it, then record `next` for `secs`
    Record {
        finished: Option<Chunk>,
        next: Chunk,
        secs: u64,
    },
    /// Send the transcript in `range` to the LLM
    Ask {
        run: u64,
        range: LiveRequestRange,
        transcript: String,
    },
    /// Add the request and its answer to the chat
    Show {
        request: Message,
        reply: String,
    },
    /// The recent transcript, for the debug preview
    Preview(String),
    Status(&'static str),
    Error(String),
    /// Live ended: discard the recording and reset the controls
    Stopped,
}

/// Decides when Live records, transcribes and answers. It holds no handles and reads
/// no clock or settings: the UI passes them in and executes the returned actions.
#[derive(Debug, Default)]
pub struct LiveScheduler {
    last_run: u64,
    run: Option<Run>,
}

#[derive(Debug)]
struct Run {
    id: u64,
    chunk_secs: u64,
    session: LiveSession,
    recording: Option<Chunk>,
    results: ChunkQueue<(Chunk, Heard)>,
    /// Answer now waits for its chunk; a second press must not start another.
    answer_now_pending: bool,
    next_seq: u64,
}

impl LiveScheduler {
    pub fn is_active(&self) -> bool {
        self.run.is_some()
    }

    /// `auto_answer` is the setting to answer each finished utterance.
    pub fn handle(&mut self, event: Event, now: DateTime<Utc>, auto_answer: bool) -> Vec<Action> {
        let mut out = Vec::new();
        match event {
            Event::Start { chunk_secs } => {
                self.last_run += 1;
                let run = self.run.insert(Run::new(self.last_run, chunk_secs));
                run.record(None, now, &mut out);
            }
            Event::Stop => {
                if let Some(mut run) = self.run.take() {
                    run.close_utterance(None, &mut out);
                    out.push(Action::Stopped);
                }
            }
            Event::ChunkEnded { run, seq } => {
                if let Some(run) = self.current(run) {
                    // Answer now may have ended this chunk already.
                    if let Some(chunk) = run.recording.take_if(|chunk| chunk.seq == seq) {
                        run.record(Some(chunk), now, &mut out);
                    }
                }
            }
            Event::AnswerNow => match self.run.as_mut() {
                Some(run) => run.answer_now(now, &mut out),
                None => out.push(Action::Error("Live is not active".to_string())),
            },
            Event::Transcribed { chunk, heard } => {
                if let Some(run) = self.current(chunk.run) {
                    run.transcribed(chunk, heard, now, auto_answer, &mut out);
                }
            }
            Event::Answered {
                run,
                range,
                request,
                reply,
                chat_open,
            } => {
                if let Some(run) = self.current(run) {
                    run.answered(range, request, reply, chat_open, &mut out);
                }
            }
            Event::AnswerFailed { run, range, error } => {
                if let Some(run) = self.current(run) {
                    if run.session.in_flight == Some(range) {
                        run.session.in_flight = None;
                    }
                    out.push(Action::Error(error));
                }
            }
        }
        out
    }

    /// The active run, if it is `id`: a completion from an earlier run is dropped.
    fn current(&mut self, id: u64) -> Option<&mut Run> {
        self.run.as_mut().filter(|run| run.id == id)
    }
}

impl Run {
    fn new(id: u64, chunk_secs: u64) -> Self {
        Self {
            id,
            chunk_secs,
            session: LiveSession::default(),
            recording: None,
            results: ChunkQueue::new(1),
            answer_now_pending: false,
            next_seq: 1,
        }
    }

    /// End `finished`, if any, and start recording the next chunk.
    fn record(&mut self, finished: Option<Chunk>, now: DateTime<Utc>, out: &mut Vec<Action>) {
        let next = Chunk {
            run: self.id,
            seq: self.next_seq,
            started_at: now,
            answer_now: false,
        };
        self.next_seq += 1;
        self.recording = Some(next);
        out.push(Action::Record {
            finished,
            next,
            secs: self.chunk_secs,
        });
    }

    fn answer_now(&mut self, now: DateTime<Utc>, out: &mut Vec<Action>) {
        if self.answer_now_pending {
            out.push(Action::Status("Live · transcribing"));
        } else if self.session.in_flight.is_some() {
            out.push(Action::Status("Live · thinking"));
        } else {
            self.answer_now_pending = true;
            match self.recording.take() {
                // Keep listening while the flushed chunk is transcribed.
                Some(chunk) => {
                    let finished = Chunk {
                        answer_now: true,
                        ..chunk
                    };
                    self.record(Some(finished), now, out);
                }
                None => {
                    self.finish_answer_now(None, out);
                    self.record(None, now, out);
                }
            }
        }
    }

    /// Queue a transcribed chunk and apply every chunk that is now in recording order.
    fn transcribed(
        &mut self,
        chunk: Chunk,
        heard: Heard,
        now: DateTime<Utc>,
        auto_answer: bool,
        out: &mut Vec<Action>,
    ) {
        if let Heard::Failed(error) = &heard {
            out.push(Action::Error(error.clone()));
        }
        for (chunk, heard) in self.results.push(chunk.seq, (chunk, heard)) {
            match heard {
                Heard::Speech(text) => self.speech(chunk, &text, now, auto_answer, out),
                // Answer now closes the utterance itself.
                Heard::Silence if !chunk.answer_now => self.silence(chunk.seq, auto_answer, out),
                Heard::Silence | Heard::Failed(_) => {}
            }
            if chunk.answer_now {
                self.finish_answer_now(Some(chunk.seq), out);
            }
        }
    }

    fn speech(
        &mut self,
        chunk: Chunk,
        text: &str,
        now: DateTime<Utc>,
        auto_answer: bool,
        out: &mut Vec<Action>,
    ) {
        self.session
            .append_to_pending(chunk.seq, chunk.started_at, now, text);
        out.push(Action::Preview(self.session.preview()));
        let too_long = self
            .session
            .pending_span()
            .is_some_and(|span| span >= MAX_PENDING_CHUNKS);
        // A long utterance closes here, and the silence after it finds nothing left to close.
        if too_long && self.close_utterance(Some(chunk.seq), out) && auto_answer {
            self.ask(false, out);
        } else {
            out.push(Action::Status("Live · listening"));
        }
    }

    fn silence(&mut self, seq: u64, auto_answer: bool, out: &mut Vec<Action>) {
        if self.close_utterance(Some(seq), out) && auto_answer {
            self.ask(false, out);
        } else {
            out.push(Action::Status("Live · listening"));
        }
    }

    fn finish_answer_now(&mut self, closing_seq: Option<u64>, out: &mut Vec<Action>) {
        self.answer_now_pending = false;
        let closed = self.close_utterance(closing_seq, out);
        if closed || self.session.pending_range().is_some() {
            self.ask(true, out);
        } else {
            out.push(Action::Status("Live · no new transcript"));
        }
    }

    /// Move the open utterance into the transcript. Returns false if there was none.
    fn close_utterance(&mut self, closing_seq: Option<u64>, out: &mut Vec<Action>) -> bool {
        let (from_seq, to_seq) = (self.session.pending_from_seq, self.session.pending_to_seq);
        let Some(closing_seq) = closing_seq.or(to_seq) else {
            return false;
        };
        let Some(segment) = self.session.take_pending_segment(closing_seq) else {
            return false;
        };
        tracing::info!(
            "closed utterance seq={} chunks={}-{} len={}",
            segment.seq,
            from_seq.unwrap_or(segment.seq),
            to_seq.unwrap_or(segment.seq),
            segment.text.len()
        );
        self.session.transcript.append(segment);
        out.push(Action::Preview(self.session.preview()));
        true
    }

    fn ask(&mut self, manual: bool, out: &mut Vec<Action>) {
        if self.session.in_flight.is_some() {
            out.push(Action::Status("Live · thinking"));
            return;
        }
        let Some(range) = self.session.pending_range() else {
            if manual {
                out.push(Action::Status("Live · no new transcript"));
            }
            return;
        };
        self.session.in_flight = Some(range);
        out.push(Action::Ask {
            run: self.id,
            range,
            transcript: self.session.transcript.compact_text(range),
        });
    }

    fn answered(
        &mut self,
        range: LiveRequestRange,
        request: Message,
        reply: String,
        chat_open: bool,
        out: &mut Vec<Action>,
    ) {
        if self.session.transcript.max_seq() > range.to_seq {
            // Speech closed while the answer ran: ask once about the whole newer range.
            self.session.in_flight = None;
            self.ask(false, out);
            return;
        }
        self.session.mark_evaluated(range);
        if is_no_suggestion(&reply) {
            out.push(Action::Status("Live · no suggestion"));
        } else if !chat_open {
            // The chat this answer belongs to was cleared or replaced.
            out.push(Action::Status("Live · listening"));
        } else {
            out.push(Action::Show { request, reply });
            out.push(Action::Status("Live · answered"));
        }
    }
}

fn normalize_utterance(parts: &[String]) -> String {
    parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn live_transcript_message(
    content: String,
    image: Option<crate::core::state::ImageData>,
) -> Message {
    Message {
        role: Role::User,
        content: format!("Live transcript:\n{}", content.trim()),
        image,
    }
}

pub fn is_no_suggestion(response: &str) -> bool {
    response.trim().starts_with(NO_SUGGESTION)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scheduler driven the way the UI drives it, at a fixed time
    struct Harness {
        live: LiveScheduler,
        auto_answer: bool,
    }

    impl Harness {
        fn start() -> Self {
            let mut harness = Self {
                live: LiveScheduler::default(),
                auto_answer: true,
            };
            harness.send(Event::Start { chunk_secs: 4 });
            harness
        }

        /// Actions without the debug preview
        fn send(&mut self, event: Event) -> Vec<Action> {
            let mut actions = self
                .live
                .handle(event, DateTime::UNIX_EPOCH, self.auto_answer);
            actions.retain(|a| !matches!(a, Action::Preview(_)));
            actions
        }

        fn run(&self) -> u64 {
            self.live.last_run
        }

        /// Let the recording chunk's timer run out and return the finished chunk.
        fn end_chunk(&mut self) -> Chunk {
            let seq = self.live.run.as_ref().unwrap().recording.unwrap().seq;
            let actions = self.send(Event::ChunkEnded {
                run: self.run(),
                seq,
            });
            match actions.as_slice() {
                [Action::Record {
                    finished: Some(chunk),
                    ..
                }] => *chunk,
                other => panic!("expected one recording, got {other:?}"),
            }
        }

        fn answer_now(&mut self) -> Chunk {
            match self.send(Event::AnswerNow).as_slice() {
                [Action::Record {
                    finished: Some(chunk),
                    ..
                }] => *chunk,
                other => panic!("expected the chunk flushed, got {other:?}"),
            }
        }

        fn heard(&mut self, chunk: Chunk, heard: Heard) -> Vec<Action> {
            self.send(Event::Transcribed { chunk, heard })
        }

        fn said(&mut self, chunk: Chunk, text: &str) -> Vec<Action> {
            self.heard(chunk, Heard::Speech(text.to_string()))
        }

        fn answered(&mut self, run: u64, range: LiveRequestRange, reply: &str) -> Vec<Action> {
            self.send(Event::Answered {
                run,
                range,
                request: live_transcript_message(String::new(), None),
                reply: reply.to_string(),
                chat_open: true,
            })
        }
    }

    /// A run that has asked about one utterance and waits for the answer
    fn asked() -> (Harness, LiveRequestRange) {
        let mut live = Harness::start();
        let (one, two) = (live.end_chunk(), live.end_chunk());
        live.said(one, "question");
        let (range, _) = asks(&live.heard(two, Heard::Silence))[0];
        (live, range)
    }

    fn asks(actions: &[Action]) -> Vec<(LiveRequestRange, &str)> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Ask {
                    range, transcript, ..
                } => Some((*range, transcript.as_str())),
                _ => None,
            })
            .collect()
    }

    fn statuses(actions: &[Action]) -> Vec<&'static str> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Status(text) => Some(*text),
                _ => None,
            })
            .collect()
    }

    fn range(from_seq: u64, to_seq: u64) -> LiveRequestRange {
        LiveRequestRange { from_seq, to_seq }
    }

    #[test]
    fn start_records_and_each_timer_starts_the_next_chunk() {
        let mut live = Harness::start();
        let first = live.end_chunk();
        let second = live.end_chunk();

        assert_eq!((first.seq, second.seq), (1, 2));
        assert!(!first.answer_now);
    }

    #[test]
    fn silence_after_speech_asks_about_the_utterance() {
        let mut live = Harness::start();
        let (one, two, three) = (live.end_chunk(), live.end_chunk(), live.end_chunk());

        assert!(asks(&live.said(one, "Can you explain")).is_empty());
        assert!(asks(&live.said(two, "ownership?")).is_empty());
        let actions = live.heard(three, Heard::Silence);

        assert_eq!(
            asks(&actions),
            [(range(3, 3), "Can you explain ownership?")]
        );
    }

    #[test]
    fn without_auto_answer_silence_only_closes_the_utterance() {
        let mut live = Harness::start();
        live.auto_answer = false;
        let (one, two) = (live.end_chunk(), live.end_chunk());

        live.said(one, "question");
        let actions = live.heard(two, Heard::Silence);

        assert!(asks(&actions).is_empty());
        assert_eq!(statuses(&actions), ["Live · listening"]);
        // Answer now finds the closed utterance.
        let flushed = live.answer_now();
        let actions = live.heard(flushed, Heard::Silence);
        assert_eq!(asks(&actions), [(range(2, 2), "question")]);
    }

    #[test]
    fn a_long_utterance_closes_at_the_length_limit() {
        let mut live = Harness::start();
        let chunks: Vec<_> = (0..MAX_PENDING_CHUNKS).map(|_| live.end_chunk()).collect();

        for chunk in &chunks[..chunks.len() - 1] {
            assert!(asks(&live.said(*chunk, "word")).is_empty());
        }
        let actions = live.said(*chunks.last().unwrap(), "end");
        let last = MAX_PENDING_CHUNKS;
        assert_eq!(
            asks(&actions),
            [(range(last, last), "word word word word word end")]
        );

        // The silence after it finds nothing left to close.
        let silent = live.end_chunk();
        assert!(asks(&live.heard(silent, Heard::Silence)).is_empty());
    }

    #[test]
    fn results_apply_in_recording_order() {
        let mut live = Harness::start();
        let (one, two, three) = (live.end_chunk(), live.end_chunk(), live.end_chunk());

        assert!(live.heard(three, Heard::Silence).is_empty());
        assert!(live.said(two, "second").is_empty());
        let actions = live.said(one, "first");

        assert_eq!(asks(&actions), [(range(3, 3), "first second")]);
    }

    #[test]
    fn a_failed_chunk_shows_its_error_and_lets_later_ones_through() {
        let mut live = Harness::start();
        let (one, two, three) = (live.end_chunk(), live.end_chunk(), live.end_chunk());

        live.said(two, "after the gap");
        live.heard(three, Heard::Silence);
        let actions = live.heard(one, Heard::Failed("STT failed".to_string()));

        assert!(matches!(&actions[0], Action::Error(e) if e == "STT failed"));
        assert_eq!(asks(&actions), [(range(3, 3), "after the gap")]);
    }

    #[test]
    fn answer_now_flushes_the_chunk_and_answers_once_it_is_transcribed() {
        let mut live = Harness::start();
        let one = live.end_chunk();
        live.said(one, "is this");

        let flushed = live.answer_now();
        assert!(flushed.answer_now);
        assert_eq!(flushed.seq, 2);
        // The timer of the flushed chunk finds it gone.
        let stale_timer = live.send(Event::ChunkEnded {
            run: live.run(),
            seq: 2,
        });
        assert!(stale_timer.is_empty());

        let actions = live.said(flushed, "fine?");
        assert_eq!(asks(&actions), [(range(2, 2), "is this fine?")]);
    }

    #[test]
    fn answer_now_ignores_presses_while_it_waits() {
        let mut live = Harness::start();
        let one = live.end_chunk();
        live.said(one, "question");
        let flushed = live.answer_now();

        let again = live.send(Event::AnswerNow);
        assert_eq!(statuses(&again), ["Live · transcribing"]);
        assert!(!again.iter().any(|a| matches!(a, Action::Record { .. })));

        let actions = live.heard(flushed, Heard::Silence);
        let (range, _) = asks(&actions)[0];
        let thinking = live.send(Event::AnswerNow);
        assert_eq!(statuses(&thinking), ["Live · thinking"]);

        live.answered(live.run(), range, "Say yes.");
        live.answer_now();
    }

    #[test]
    fn a_failed_flush_clears_answer_now() {
        let mut live = Harness::start();
        let flushed = live.answer_now();

        let actions = live.heard(flushed, Heard::Failed("Live flush skipped".to_string()));
        assert_eq!(statuses(&actions), ["Live · no new transcript"]);

        // A new press flushes again instead of waiting forever.
        live.answer_now();
    }

    #[test]
    fn a_failed_answer_clears_the_request_and_allows_another() {
        let (mut live, range) = asked();

        let failed = live.send(Event::AnswerFailed {
            run: live.run(),
            range,
            error: "LLM failed".to_string(),
        });
        assert!(matches!(failed.as_slice(), [Action::Error(_)]));

        let flushed = live.answer_now();
        let actions = live.heard(flushed, Heard::Silence);
        assert_eq!(asks(&actions), [(range, "question")]);
    }

    #[test]
    fn completions_from_an_earlier_run_are_dropped() {
        let (mut live, range) = asked();
        let old_run = live.run();
        let late_chunk = live.end_chunk();

        live.send(Event::Stop);
        live.send(Event::Start { chunk_secs: 4 });

        assert!(live.said(late_chunk, "late").is_empty());
        assert!(live.answered(old_run, range, "Late answer.").is_empty());
        let failed = live.send(Event::AnswerFailed {
            run: old_run,
            range,
            error: "LLM failed".to_string(),
        });
        assert!(failed.is_empty());
        let stale_timer = live.send(Event::ChunkEnded {
            run: old_run,
            seq: 1,
        });
        assert!(stale_timer.is_empty());
        // The new run starts from chunk 1.
        assert_eq!(live.end_chunk().seq, 1);
    }

    #[test]
    fn stop_closes_the_utterance_without_answering() {
        let mut live = Harness::start();
        let one = live.end_chunk();
        live.said(one, "unfinished");

        let actions = live.send(Event::Stop);

        assert!(matches!(actions.as_slice(), [Action::Stopped]));
        assert!(!live.live.is_active());
        assert!(live.send(Event::Stop).is_empty());
    }

    #[test]
    fn an_answer_is_shown_only_in_the_chat_that_asked() {
        let (mut live, range) = asked();

        let actions = live.send(Event::Answered {
            run: live.run(),
            range,
            request: live_transcript_message("question".to_string(), None),
            reply: "Answer.".to_string(),
            chat_open: false,
        });

        assert!(!actions.iter().any(|a| matches!(a, Action::Show { .. })));
        assert_eq!(statuses(&actions), ["Live · listening"]);
        // The range counts as answered.
        let flushed = live.answer_now();
        let actions = live.heard(flushed, Heard::Silence);
        assert_eq!(statuses(&actions), ["Live · no new transcript"]);
    }

    #[test]
    fn an_answer_in_the_open_chat_is_shown() {
        let (mut live, range) = asked();

        let actions = live.answered(live.run(), range, "Answer.");
        assert!(matches!(&actions[0], Action::Show { reply, .. } if reply == "Answer."));
        assert_eq!(statuses(&actions), ["Live · answered"]);
    }

    #[test]
    fn no_suggestion_shows_nothing_in_the_chat() {
        let (mut live, range) = asked();

        let actions = live.answered(live.run(), range, "NO_SUGGESTION");

        assert!(!actions.iter().any(|a| matches!(a, Action::Show { .. })));
        assert_eq!(statuses(&actions), ["Live · no suggestion"]);
    }

    #[test]
    fn a_stale_answer_asks_once_about_the_expanded_range() {
        let mut live = Harness::start();
        let (one, two, three, four) = (
            live.end_chunk(),
            live.end_chunk(),
            live.end_chunk(),
            live.end_chunk(),
        );
        live.said(one, "first");
        let (stale, _) = asks(&live.heard(two, Heard::Silence))[0];
        live.said(three, "second");
        let blocked = live.heard(four, Heard::Silence);
        assert!(asks(&blocked).is_empty());
        assert_eq!(statuses(&blocked), ["Live · thinking"]);

        let actions = live.answered(live.run(), stale, "Old answer.");

        assert!(!actions.iter().any(|a| matches!(a, Action::Show { .. })));
        assert_eq!(asks(&actions), [(range(2, 4), "first\nsecond")]);
        // The expanded request is in flight, so nothing asks again.
        let silent = live.end_chunk();
        assert!(asks(&live.heard(silent, Heard::Silence)).is_empty());
    }

    #[test]
    fn chunk_queue_releases_results_in_recording_order() {
        let mut queue = ChunkQueue::new(1);

        assert!(queue.push(2, "two").is_empty());
        assert!(queue.push(3, "three").is_empty());
        assert_eq!(queue.push(1, "one"), ["one", "two", "three"]);
        assert_eq!(queue.push(4, "four"), ["four"]);
    }

    fn session() -> LiveSession {
        LiveSession::default()
    }

    fn segment(seq: u64, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            seq,
            started_at: Utc::now(),
            ended_at: Utc::now(),
            text: text.to_string(),
        }
    }

    #[test]
    fn transcript_is_ordered_by_sequence() {
        let mut buffer = LiveTranscriptBuffer::default();
        buffer.append(segment(2, "second"));
        buffer.append(segment(1, "first"));

        let range = buffer.pending_range_after(0).unwrap();
        assert_eq!(buffer.compact_text(range), "first\nsecond");
    }

    #[test]
    fn no_suggestion_is_exact_internal_sentinel() {
        assert!(is_no_suggestion("NO_SUGGESTION"));
        assert!(is_no_suggestion(" NO_SUGGESTION\n"));
        assert!(is_no_suggestion(
            "NO_SUGGESTION\n\n(This is not a question)"
        ));
        assert!(!is_no_suggestion("No suggestion."));
        assert!(!is_no_suggestion("The answer is NO_SUGGESTION here"));
    }

    #[test]
    fn duplicate_in_flight_range_is_ignored() {
        let mut session = session();
        session.transcript.append(segment(1, "question"));
        let range = session.pending_range().unwrap();
        session.in_flight = Some(range);

        assert_eq!(session.pending_range(), None);
    }

    #[test]
    fn stale_in_flight_reschedules_one_expanded_range() {
        let mut session = session();
        session.transcript.append(segment(1, "first question"));
        let stale_range = session.pending_range().unwrap();
        session.in_flight = Some(stale_range);

        session.transcript.append(segment(2, "newer question"));
        session.in_flight = None;
        let expanded_range = session.pending_range().unwrap();

        assert_eq!(
            expanded_range,
            LiveRequestRange {
                from_seq: 1,
                to_seq: 2,
            }
        );
        session.in_flight = Some(expanded_range);
        assert_eq!(session.pending_range(), None);
    }

    #[test]
    fn append_to_pending_two_chunks_joins_with_space() {
        let mut session = session();
        let now = Utc::now();
        session.append_to_pending(1, now, now, "Can you explain");
        session.append_to_pending(2, now, now, "ownership?");

        let segment = session.take_pending_segment(2).unwrap();

        assert_eq!(segment.text, "Can you explain ownership?");
        assert_eq!(segment.seq, 2);
    }

    #[test]
    fn normalize_utterance_collapses_whitespace() {
        let parts = vec![
            "  Can   you  ".to_string(),
            "".to_string(),
            " explain\nownership? ".to_string(),
        ];

        assert_eq!(normalize_utterance(&parts), "Can you explain ownership?");
    }

    #[test]
    fn take_pending_segment_returns_none_when_empty() {
        let mut session = session();

        assert!(session.take_pending_segment(1).is_none());
    }

    #[test]
    fn take_pending_segment_resets_state() {
        let mut session = session();
        let now = Utc::now();
        session.append_to_pending(1, now, now, "question");

        assert!(session.take_pending_segment(1).is_some());

        assert!(!session.has_pending());
        assert_eq!(session.pending_from_seq, None);
        assert_eq!(session.pending_to_seq, None);
        assert_eq!(session.pending_started_at, None);
        assert_eq!(session.pending_ended_at, None);
    }

    #[test]
    fn pending_span_tracks_chunk_range() {
        let mut session = session();
        let now = Utc::now();
        session.append_to_pending(3, now, now, "first");
        session.append_to_pending(5, now, now, "third");

        assert_eq!(session.pending_span(), Some(3));
    }
}
