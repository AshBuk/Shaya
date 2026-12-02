# Shaya Architecture

## Overview

Shaya is an AI assistant that runs as a compositor overlay. Whether it appears in screenshots and screen sharing depends on the compositor: see [OVERLAY_GUIDE.md](OVERLAY_GUIDE.md).

## Core Principle

**One Rust binary, one unified window:**
- **Unified Window** — GTK4 + layer-shell + libadwaita (ALL functionality in one window)

**No web technologies. Pure native GTK4.**

---

## Architecture Diagram

```
┌─────────────────────────────────────────────────────────────┐
│                    SHAYA BINARY                          │
│                   (Pure Rust + GTK4)                        │
├─────────────────────────────────────────────────────────────┤
│                                                             │
│   ┌─────────────────────────────────────────────────────┐   │
│   │            UNIFIED WINDOW                            │   │
│   │       GTK4 + gtk4-layer-shell + libadwaita          │   │
│   │                                                     │   │
│   │   ┌─────────────────────────────────────────────┐   │   │
│   │   │  ViewStack with tabs:                       │   │   │
│   │   │  - Chat View (AI interaction)               │   │   │
│   │   │  - Settings View (API keys, models)         │   │   │
│   │   │  - Prompts View (system prompts)            │   │   │
│   │   │  - History View (conversations)             │   │   │
│   │   │  - Cheatsheets View (markdown notes)        │   │   │
│   │   │  - Meetings View (recordings, transcript)   │   │   │
│   │   └─────────────────────────────────────────────┘   │   │
│   │                                                     │   │
│   │   Wayland: zwlr-layer-shell-v1 → overlay surface    │   │
│   │   GNOME, X11: Fallback → normal window              │   │
│   └─────────────────────────────────────────────────────┘   │
│                            ↕                                │
│   ┌─────────────────────────────────────────────────────┐   │
│   │              RUST CORE                              │   │
│   │                                                     │   │
│   │   - Audio capture (PipeWire/PulseAudio)             │   │
│   │   - Screenshot capture (grim/spectacle/XDG Portal)  │   │
│   │   - AI/STT API calls (ureq, blocking)               │   │
│   │   - State management (Rc<RefCell<State>>)           │   │
│   │   - Settings persistence (XDG dirs)                 │   │
│   └─────────────────────────────────────────────────────┘   │
│                                                             │
└─────────────────────────────────────────────────────────────┘
```

---

## Project Structure

```
Shaya/
├── Cargo.toml
├── Cargo.lock
├── rustfmt.toml
├── clippy.toml
├── src/
│   ├── main.rs              # Entry point
│   ├── lib.rs               # Library root
│   ├── core/
│   │   ├── api/             # LLM + Whisper STT clients
│   │   ├── audio/           # Capture, VAD, chunking, encoding
│   │   ├── capture/         # Screenshot capture (multi-DE)
│   │   ├── state/           # AppState, Session, Settings, persistence
│   │   ├── history.rs       # Saved conversations, one file each
│   │   ├── meeting.rs       # Meeting lifecycle, transcription, analysis
│   │   ├── models.rs        # AI/STT model constants
│   │   ├── lock.rs          # Single-instance lock + SIGUSR1 signaling
│   │   └── utils.rs         # Shared utilities
│   └── ui/
│       ├── stealth.rs       # Main window (GTK4 + layer-shell)
│       ├── layer_shell.rs   # Layer-shell init / fallback
│       ├── header.rs        # Header bar with navigation
│       ├── store.rs         # Shared state and when it is saved
│       └── views/
│           ├── chat/        # Chat UI, messaging, audio, markdown
│           ├── settings.rs  # API keys, model selection, theme
│           ├── history.rs      # Past conversations
│           ├── prompts.rs      # System prompts editor
│           ├── cheatsheets.rs  # Quick-access markdown notes
│           └── meetings.rs     # Meeting recording and transcription
├── assets/
│   └── io.github.ashbuk.shaya.desktop  # Desktop entry
├── docker/
│   ├── Dockerfile
│   ├── docker-compose.yml
│   └── docker-build.sh
├── dev                         # Entry point: ./dev <command>
├── scripts/
│   ├── run, debug, logs        # Runtime scripts
│   ├── docker, lint, fmt       # Build/quality scripts
│   ├── test-stealth            # Stealth mode verification
│   └── README.md
└── docs/
    └── *.md
```

---

## Unified Stealth Window

### Purpose
Single window containing ALL functionality. On Hyprland a layer rule blacks it out in captures, other compositors show it (see [OVERLAY_GUIDE.md](OVERLAY_GUIDE.md)).

### UI Structure
```
┌──────────────────────────────────────────┐
│  🤫 Shaya  [Chat][⚙️][📝][📜][📋][⏺]   │  ← Tab switcher
├──────────────────────────────────────────┤
│                                          │
│           Active View Content            │  ← ViewStack
│                                          │
└──────────────────────────────────────────┘
```

### Views
1. **Chat** — AI interaction, voice input, screenshots
2. **Settings** — API keys, model selection, theme, opacity
3. **Prompts** — System prompts editor (multiple active)
4. **History** — Past conversations (browse, continue, delete)
5. **Cheatsheets** — Quick-access markdown notes with live preview
6. **Meetings** — Record, transcribe, AI analysis

---

## State Management

`core::state` holds two kinds of state. `AppState` is what goes to `settings.json`: settings, prompts, active prompts and cheatsheets. `Session` lives only while the app runs: the open chat, its generation, the ID of a failed Save to History and the load errors. `StateFile` reads and writes the file, and refuses to write when an unreadable file could not be moved aside.

In `Settings` each provider keeps its API key and model together in a `ProviderConfig`, and the OpenAI-compatible server adds its URL and whether its model reads images. Chat and speech-to-text keys stay apart even for the same provider. `llm()` and `stt()` return the config of a provider, `active_llm()` and `active_stt()` that of the selected one. A config without a model takes the provider's default on load.

`core::history` keeps each saved conversation in its own file, so a settings change does not rewrite conversations and a broken settings file does not hide them. Loading skips a file it cannot read, keeps it on disk and reports it. A new conversation never takes the ID of an existing file, readable or not.

`ui::store::Store` owns the state, the session and the history, and is shared by the views. They read through `store.state()` and `store.session()` and change the saved state only through `store.update(|state| ...)`, which saves 500 ms after the last change. `store.save_now()` writes at once and returns the result, for the prompt and cheatsheet editors. At exit the store writes any pending change. A borrow from `store.state()` must end before `update`.

Conversations are read through `store.history()` and change through `store.save_conversation()` and `store.delete_conversation()`, which write at once and return the result. The list in memory changes only after its file did. A retry after a failed save writes the same conversation again instead of adding a second one.

Live decides in `core::live::LiveScheduler` and acts in `LiveController` in the chat view. The scheduler takes events (Start, Stop, a chunk timer, Answer now, a finished transcription or answer) and returns actions: record the next chunk, ask the LLM, show an answer, set the status. It reads no clock and no settings, so tests drive it directly. The controller owns the recorder, the timers and the requests, and reports their results back as events. Each Start begins a new run, and results from an earlier run are dropped. An answer whose chat was cleared or replaced is not shown.

### Persistence
- **Config:** `~/.config/shaya/settings.json`
- **Settings:** stored in `settings.json`
- **History:** `~/.local/share/shaya/history/<id>.json`, one file per conversation
- **Meetings data:** `~/.local/share/shaya/meetings/<meeting-id>/`
  - `metadata.json`
  - `transcript.txt`
  - `analysis.md`
  - `system.wav` / `mic.wav`, kept until transcription succeeds
  - `system.opus` / `mic.opus` / `mixed.opus`

These directories are `0700`, and `metadata.json`, `transcript.txt` and `analysis.md` are `0600`. Temporary audio and screenshots, the lock file and `./dev debug` logs live in `$XDG_RUNTIME_DIR/shaya` (or `~/.cache/shaya`).
