// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Transcription of a meeting's audio: each source is split into parts that fit
//! the upload limit, each part's result is cached until the whole transcript is
//! saved, and the speech of all sources is ordered by time into lines.

use super::{Line, get, prepare_dir, save_transcript};
use crate::core::api::{SpeechSegment, WhisperClient};
use crate::core::audio::chunking;
use crate::core::utils;
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};

/// Audio sources of a meeting, in transcript order
const SOURCES: [&str; 2] = ["system", "mic"];

/// Pick the audio file of each source separately: WAV when it exists (it can be
/// split to fit the upload limit), otherwise the OPUS copy.
fn transcribable_files_in(dir: &Path) -> Vec<PathBuf> {
    SOURCES
        .iter()
        .filter_map(|source| {
            ["wav", "opus"]
                .iter()
                .map(|extension| dir.join(format!("{source}.{extension}")))
                .find(|path| path.exists())
        })
        .collect()
}

/// Transcribe a meeting's audio files. Any failed part fails the whole operation, so the
/// user can retry: parts that already succeeded are kept on disk and not billed twice.
/// Call this from a blocking thread with its own connection.
pub fn transcribe(
    conn: &mut Connection,
    id: i64,
    stt_provider: crate::core::state::SttProvider,
    stt_api_key: &str,
    stt_model: &str,
) -> Result<()> {
    let meeting = get(conn, id)?.context("The meeting no longer exists")?;
    let meeting_dir = prepare_dir(&meeting.dir)?;
    let audio_files = transcribable_files_in(&meeting_dir);
    if audio_files.is_empty() {
        bail!("No audio files found for meeting {}", meeting.dir);
    }

    let parts_dir = meeting_dir.join("chunks");
    utils::ensure_private_dir(&parts_dir)?;
    let mut parts = Vec::new();
    for path in &audio_files {
        let source = source_of(path);
        if path.extension().is_some_and(|ext| ext == "wav") {
            for (index, chunk) in chunking::chunk_wav(path, &parts_dir)?
                .into_iter()
                .enumerate()
            {
                parts.push(Part {
                    path: chunk,
                    source,
                    offset_secs: (index as u64 * chunking::DEFAULT_CHUNK_SECS) as f64,
                });
            }
        } else {
            parts.push(Part {
                path: path.clone(),
                source,
                offset_secs: 0.0,
            });
        }
    }

    tracing::info!("Transcribing {} parts for {}", parts.len(), meeting.dir);
    let client = WhisperClient::new(stt_provider, stt_api_key, stt_model);
    let multi_source = audio_files.len() > 1;
    // Timestamps interleave the sources; without them a part is ordered by its start.
    let timed = multi_source && client.has_timestamps();
    let lines = transcribe_parts(&parts, &parts_dir, multi_source, |path| {
        if timed {
            client.transcribe_segments(path)
        } else {
            client
                .transcribe(path)
                .map(|text| vec![SpeechSegment { start: 0.0, text }])
        }
    })?;

    save_transcript(conn, id, &lines)?;
    if let Err(e) = fs::remove_dir_all(&parts_dir) {
        tracing::warn!("Failed to remove {}: {e}", parts_dir.display());
    }
    remove_converted_wavs(&meeting_dir);
    tracing::info!(
        "Transcription complete for {} ({} lines)",
        meeting.dir,
        lines.len()
    );
    Ok(())
}

/// One uploaded piece of a source recording.
struct Part {
    path: PathBuf,
    source: &'static str,
    /// Where the part starts in its source recording.
    offset_secs: f64,
}

/// Speech placed on the meeting timeline.
struct Spoken {
    at: f64,
    part: usize,
    source: &'static str,
    text: String,
}

/// Transcribe every part, caching each result next to the parts.
fn transcribe_parts(
    parts: &[Part],
    cache_dir: &Path,
    multi_source: bool,
    mut transcribe: impl FnMut(&Path) -> Result<Vec<SpeechSegment>>,
) -> Result<Vec<Line>> {
    let mut spoken = Vec::new();
    let mut failures = Vec::new();

    for (index, part) in parts.iter().enumerate() {
        let cache = cache_of(part, cache_dir);
        let cached = fs::read(&cache)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<SpeechSegment>>(&bytes).ok());
        let segments = match cached {
            Some(segments) => segments,
            None => match transcribe(&part.path) {
                Ok(segments) => {
                    utils::write_private(&cache, &serde_json::to_vec(&segments)?)?;
                    segments
                }
                Err(e) => {
                    tracing::warn!("Transcription error for {}: {e:#}", part.path.display());
                    failures.push(format!("{e:#}"));
                    continue;
                }
            },
        };
        spoken.extend(segments.into_iter().map(|segment| Spoken {
            at: part.offset_secs + segment.start,
            part: index,
            source: part.source,
            text: segment.text,
        }));
    }

    if let Some(first) = failures.first() {
        bail!(
            "{} of {} parts failed, retry to continue: {}",
            failures.len(),
            parts.len(),
            first
        );
    }
    let lines = to_lines(spoken, multi_source);
    if lines.is_empty() {
        // A retry asks again, perhaps with another model.
        for part in parts {
            let _ = fs::remove_file(cache_of(part, cache_dir));
        }
        bail!("No speech was recognized in the recording");
    }
    Ok(lines)
}

/// Where the result of `part` is kept until the transcript is saved
fn cache_of(part: &Part, dir: &Path) -> PathBuf {
    let stem = part.path.file_stem().unwrap_or_default().to_string_lossy();
    dir.join(format!("{stem}.json"))
}

/// Order speech by time. A new line starts wherever the speech moves to another part;
/// it names its source when there are several.
fn to_lines(mut spoken: Vec<Spoken>, multi_source: bool) -> Vec<Line> {
    // Stable: segments at the same second keep their part order.
    spoken.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut lines: Vec<Line> = Vec::new();
    let mut current_part = None;
    for s in spoken {
        let text = s.text.trim();
        if text.is_empty() {
            continue;
        }
        match lines.last_mut() {
            Some(line) if current_part == Some(s.part) => {
                line.text.push(' ');
                line.text.push_str(text);
            }
            _ => {
                current_part = Some(s.part);
                lines.push(Line {
                    start_secs: s.at,
                    source: multi_source.then(|| s.source.to_string()),
                    text: text.to_string(),
                });
            }
        }
    }
    lines
}

/// The source an audio file records, from its name
fn source_of(path: &Path) -> &'static str {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.starts_with("mic") {
        "mic"
    } else {
        "system"
    }
}

/// Transcription no longer needs the large WAVs that have a compressed copy.
fn remove_converted_wavs(dir: &Path) {
    for source in SOURCES {
        if dir.join(format!("{source}.opus")).exists() {
            let _ = fs::remove_file(dir.join(format!("{source}.wav")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::meeting::labelled;
    use std::cell::RefCell;

    fn part(path: &Path, source: &'static str, offset_secs: f64) -> Part {
        Part {
            path: path.to_path_buf(),
            source,
            offset_secs,
        }
    }

    fn render(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|l| labelled(l.source.as_deref(), &l.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn said(start: f64, text: &str) -> Vec<SpeechSegment> {
        vec![SpeechSegment {
            start,
            text: text.to_string(),
        }]
    }

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, "audio").unwrap();
        path
    }

    #[test]
    fn each_source_picks_its_own_format() {
        let dir = tempfile::tempdir().unwrap();
        let system = touch(dir.path(), "system.opus");
        let mic = touch(dir.path(), "mic.wav");

        assert_eq!(transcribable_files_in(dir.path()), vec![system, mic]);
    }

    #[test]
    fn wav_wins_over_its_opus_copy() {
        let dir = tempfile::tempdir().unwrap();
        let wav = touch(dir.path(), "system.wav");
        touch(dir.path(), "system.opus");

        assert_eq!(transcribable_files_in(dir.path()), vec![wav]);
    }

    #[test]
    fn failed_part_fails_the_operation_and_retry_only_repeats_it() {
        let dir = tempfile::tempdir().unwrap();
        let first = touch(dir.path(), "system_chunk_000.wav");
        let second = touch(dir.path(), "system_chunk_001.wav");
        let parts = [part(&first, "system", 0.0), part(&second, "system", 600.0)];
        let calls = RefCell::new(Vec::new());

        let failed = transcribe_parts(&parts, dir.path(), false, |path| {
            calls.borrow_mut().push(path.to_path_buf());
            if path == second {
                anyhow::bail!("rate limit")
            }
            Ok(said(0.0, "one"))
        });
        assert!(failed.unwrap_err().to_string().contains("1 of 2"));

        let transcript = transcribe_parts(&parts, dir.path(), false, |path| {
            calls.borrow_mut().push(path.to_path_buf());
            Ok(said(0.0, "two"))
        })
        .unwrap();

        assert_eq!(render(&transcript), "one\ntwo");
        assert_eq!(*calls.borrow(), vec![first, second.clone(), second]);
    }

    #[test]
    fn a_transcript_without_speech_fails_and_retry_asks_again() {
        let dir = tempfile::tempdir().unwrap();
        let audio = touch(dir.path(), "system.wav");
        let parts = [part(&audio, "system", 0.0)];

        let silent = transcribe_parts(&parts, dir.path(), false, |_| Ok(said(0.0, " ")));
        assert!(silent.is_err());

        let transcript =
            transcribe_parts(&parts, dir.path(), false, |_| Ok(said(0.0, "hello"))).unwrap();
        assert_eq!(render(&transcript), "hello");
    }

    #[test]
    fn sources_are_interleaved_by_time() {
        let dir = tempfile::tempdir().unwrap();
        let system = touch(dir.path(), "system.wav");
        let mic = touch(dir.path(), "mic.wav");
        let parts = [part(&system, "system", 0.0), part(&mic, "mic", 0.0)];

        let transcript = transcribe_parts(&parts, dir.path(), true, |path| {
            Ok(if path == system {
                [
                    said(0.0, "How are you?"),
                    said(4.0, "Good."),
                    said(9.0, "Bye."),
                ]
                .concat()
            } else {
                [
                    said(2.0, "Fine, you?"),
                    said(3.0, " "),
                    said(6.0, "See you."),
                ]
                .concat()
            })
        })
        .unwrap();

        assert_eq!(transcript[2].start_secs, 4.0);
        assert_eq!(
            render(&transcript),
            "[System] How are you?\n[Mic] Fine, you?\n[System] Good.\n[Mic] See you.\n[System] Bye."
        );
    }

    #[test]
    fn only_wavs_with_a_compressed_copy_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let system = touch(dir.path(), "system.wav");
        touch(dir.path(), "system.opus");
        let mic = touch(dir.path(), "mic.wav");

        remove_converted_wavs(dir.path());

        assert!(!system.exists());
        assert!(mic.exists());
    }
}
