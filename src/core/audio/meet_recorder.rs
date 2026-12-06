// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Meeting recorder — orchestrates dual audio recording (system + optional mic)
//! and post-recording WAV-to-OPUS conversion.

use super::capture::AudioRecorder;
use super::listen::ListenRecorder;
use crate::core::db;
use crate::core::meeting::{self, Meeting, MeetingStatus};
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::core::utils::command_exists;

/// Orchestrates system audio + optional mic recording for meetings
pub struct MeetingRecorder {
    meeting: Meeting,
    system_recorder: ListenRecorder,
    mic_recorder: Option<AudioRecorder>,
    started_at: std::time::Instant,
}

impl MeetingRecorder {
    /// Start recording a new meeting in `project`
    pub fn start(conn: &mut Connection, project: i64, record_mic: bool) -> Result<Self> {
        let mut meeting = Meeting::new(record_mic);
        let meeting_dir =
            meeting::prepare_dir(&meeting.dir).context("Failed to create meeting directory")?;

        // System audio recorder (monitor source)
        let mut system_recorder = ListenRecorder::new();
        system_recorder.start(meeting_dir.join("system.wav"))?;

        // Optional mic recorder
        let mic_recorder = if record_mic {
            let mut mic = AudioRecorder::new();
            match mic.start(meeting_dir.join("mic.wav")) {
                Ok(()) => Some(mic),
                Err(e) => {
                    tracing::warn!("Failed to start mic recording: {e:#}");
                    meeting.has_mic = false;
                    meeting.last_error = Some(format!("Microphone not recorded: {e:#}"));
                    None
                }
            }
        } else {
            None
        };

        meeting.id = meeting::add(conn, project, &meeting).context("Failed to save the meeting")?;

        tracing::info!("Meeting started: {} (mic: {})", meeting.dir, record_mic);

        Ok(Self {
            meeting,
            system_recorder,
            mic_recorder,
            started_at: std::time::Instant::now(),
        })
    }

    /// Stop recording and finalize meeting.
    /// A capture failure is recorded on the meeting so the user sees it.
    pub fn stop(&mut self, conn: &mut Connection) -> Result<Meeting> {
        let mut problems: Vec<String> = self.meeting.last_error.take().into_iter().collect();
        if let Err(e) = self.system_recorder.stop() {
            problems.push(format!("System audio: {e:#}"));
        }
        if let Some(ref mut mic) = self.mic_recorder
            && let Err(e) = mic.stop()
        {
            problems.push(format!("Microphone: {e:#}"));
        }

        self.meeting.last_error = (!problems.is_empty()).then(|| problems.join("; "));
        self.meeting.duration_secs = self.started_at.elapsed().as_secs();
        self.meeting.status = MeetingStatus::Completed;

        let stopped = &self.meeting;
        meeting::update(conn, stopped.id, |m| {
            m.last_error.clone_from(&stopped.last_error);
            m.duration_secs = stopped.duration_secs;
            m.status = stopped.status;
        })
        .context("Failed to save the meeting")?;

        tracing::info!(
            "Meeting stopped: {} ({}s)",
            self.meeting.dir,
            self.meeting.duration_secs
        );

        Ok(self.meeting.clone())
    }

    /// Check if recording is active
    pub fn is_recording(&self) -> bool {
        self.system_recorder.is_listening()
    }

    /// Get elapsed recording time in seconds
    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// True when system audio capture died while the meeting is still running.
    pub fn capture_failed(&mut self) -> bool {
        self.system_recorder.has_exited()
    }
}

impl Drop for MeetingRecorder {
    /// Recording stopped without [`MeetingRecorder::stop`], at exit: save it through a
    /// connection of its own, or the next start reports the meeting as interrupted.
    fn drop(&mut self) {
        if self.is_recording() {
            let saved = db::open(&db::default_path()).and_then(|mut conn| self.stop(&mut conn));
            if let Err(e) = saved {
                tracing::error!("Failed to save the meeting at exit: {e:#}");
            }
        }
    }
}

/// Create OPUS copies for playback and long-term storage.
/// Source WAVs stay until transcription succeeds: providers take WAV and can
/// reject Opus, and only WAV can be split to fit the upload limit.
pub fn convert_to_opus(dir: &Path) {
    let converter = find_converter();
    let converter = match converter {
        Some(c) => c,
        None => {
            tracing::warn!("No OPUS encoder found (install opus-tools or ffmpeg)");
            return;
        }
    };

    // Build a mixed track for playback when both sources exist.
    let system_wav = dir.join("system.wav");
    let mic_wav = dir.join("mic.wav");
    let mixed_wav = dir.join("mixed.wav");
    if system_wav.exists() && mic_wav.exists() {
        match run_ffmpeg_mix(&system_wav, &mic_wav, &mixed_wav) {
            Ok(()) => tracing::info!("Created mixed.wav from system + mic"),
            Err(e) => tracing::warn!("Failed to create mixed.wav: {e:#}"),
        }
    }

    for name in &["system.wav", "mic.wav", "mixed.wav"] {
        let wav_path = dir.join(name);
        if !wav_path.exists() {
            continue;
        }

        let opus_path = dir.join(name.replace(".wav", ".opus"));
        let result = encode_atomically(&opus_path, |partial| match converter {
            Converter::Opusenc => run_opusenc(&wav_path, partial),
            Converter::Ffmpeg => run_ffmpeg(&wav_path, partial),
        });

        match result {
            Ok(()) => {
                // Only the playback mix is safe to drop, transcription reads the sources.
                if *name == "mixed.wav" {
                    let _ = std::fs::remove_file(&wav_path);
                }
                tracing::info!("Converted {} to OPUS", name);
            }
            Err(e) => {
                tracing::warn!("Failed to convert {name} to OPUS: {e:#}");
                // Keep WAV file on failure
            }
        }
    }
}

/// Encode under a temporary name, so a file at `opus` is always complete:
/// after transcription its presence allows deleting the source WAV.
fn encode_atomically(opus: &Path, encode: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let partial = opus.with_extension("partial.opus");
    let result = encode(&partial).and_then(|()| {
        std::fs::rename(&partial, opus)
            .with_context(|| format!("Failed to save {}", opus.display()))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

#[derive(Clone, Copy)]
enum Converter {
    Opusenc,
    Ffmpeg,
}

fn find_converter() -> Option<Converter> {
    if command_exists("opusenc") {
        Some(Converter::Opusenc)
    } else if command_exists("ffmpeg") {
        Some(Converter::Ffmpeg)
    } else {
        None
    }
}

fn run_opusenc(wav: &Path, opus: &Path) -> Result<()> {
    let status = Command::new("opusenc")
        .args([
            "--bitrate",
            "32",
            "--speech",
            &wav.to_string_lossy(),
            &opus.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("opusenc failed")?;

    if !status.success() {
        bail!("opusenc exited with {status}");
    }
    Ok(())
}

fn run_ffmpeg(wav: &Path, opus: &Path) -> Result<()> {
    let status = Command::new("ffmpeg")
        .args([
            "-i",
            &wav.to_string_lossy(),
            "-c:a",
            "libopus",
            "-b:a",
            "32k",
            "-application",
            "voip",
            "-y",
            &opus.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("ffmpeg failed")?;

    if !status.success() {
        bail!("ffmpeg exited with {status}");
    }
    Ok(())
}

fn run_ffmpeg_mix(system_wav: &Path, mic_wav: &Path, mixed_wav: &Path) -> Result<()> {
    if !command_exists("ffmpeg") {
        bail!("ffmpeg not found");
    }

    let status = Command::new("ffmpeg")
        .args([
            "-i",
            &system_wav.to_string_lossy(),
            "-i",
            &mic_wav.to_string_lossy(),
            "-filter_complex",
            "amix=inputs=2:duration=longest:dropout_transition=0",
            "-c:a",
            "pcm_s16le",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-y",
            &mixed_wav.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("ffmpeg mix failed")?;

    if !status.success() {
        bail!("ffmpeg mix exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn failed_encoder_leaves_no_opus_file() {
        let dir = tempfile::tempdir().unwrap();
        let opus = dir.path().join("system.opus");

        let result = encode_atomically(&opus, |partial| {
            fs::write(partial, "truncated").unwrap();
            Err(anyhow::anyhow!("encoder crashed"))
        });

        assert!(result.is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn finished_encoding_appears_under_the_final_name() {
        let dir = tempfile::tempdir().unwrap();
        let opus = dir.path().join("system.opus");

        encode_atomically(&opus, |partial| {
            assert!(!opus.exists());
            Ok(fs::write(partial, "audio")?)
        })
        .unwrap();

        assert_eq!(fs::read_to_string(&opus).unwrap(), "audio");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
