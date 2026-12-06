<div align="center">
<img src="icons/shaya.svg" width="180" height="180" alt="Shaya"/>

# Shaya

**AI overlay agent for Linux with a local memory. Native GTK4, Rust, Wayland.**

[![Rust](https://img.shields.io/badge/rust-1.89-orange?logo=rust)](https://www.rust-lang.org)
[![License](https://img.shields.io/github/license/AshBuk/Shaya)](LICENSE)
[![CI](https://github.com/AshBuk/Shaya/actions/workflows/ci.yml/badge.svg)](https://github.com/AshBuk/Shaya/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/AshBuk/Shaya?sort=semver)](https://github.com/AshBuk/Shaya/releases)

[![AppImage](https://img.shields.io/badge/AppImage-available-0a7cff?logo=appimage)](https://github.com/AshBuk/Shaya/releases/latest)
[![AUR](https://img.shields.io/aur/version/shaya?logo=archlinux)](https://aur.archlinux.org/packages/shaya)
[![COPR](https://img.shields.io/badge/COPR-Fedora-51a2da?logo=fedora)](https://copr.fedorainfracloud.org/coprs/ashbuk/shaya/)

</div>

Shaya lives as an overlay on the desktop: AI chat, voice transcription, screenshots, meeting recording and analysis, with a cloud provider and your own key or a model on your machine. Conversations, meetings and notes stay in a local database, sorted by project, along with the memory you accepted. All of it is searchable, and other agents such as Claude Code and Codex read it over MCP. A fast and quiet tool during deep work.

On Wayland it runs as a compositor overlay.

One Rust binary, pure GTK4.

https://github.com/user-attachments/assets/f784e2ab-19d0-4e37-95b7-e8a60eb7ab86

## Features

| | |
|---|---|
| **AI Chat** | Groq, OpenAI, Anthropic or a local model through any OpenAI-compatible server. Conversation with context, markdown rendering, system prompts |
| **Voice Capture** | Record microphone or system audio, automatic transcription |
| **Screenshots** | Full screen or area selection, auto-attached to chat as context |
| **Meeting Recorder** | Capture mic + system audio, transcribe, get AI analysis |
| **Live Assistant** | Listens to a call, transcribes it in short chunks and suggests what to say when a question comes up |
| **Prompt Library** | Manage and switch system prompts for different scenarios |
| **Notes** | Markdown notes with live preview, stored with the rest of your text |
| **Conversation History** | Browse, continue, or delete past sessions |
| **Projects** | Conversations, meetings, notes and memory belong to a project chosen in the header |
| **Memory** | Agents propose decisions, preferences and facts; only what you accept becomes memory |
| **MCP for Agents** | Claude Code, Codex, Antigravity and other MCP clients search your conversations, meetings, notes and memory, propose entries and take a screenshot with your permission |
| **Appearance** | Adjustable opacity, light/dark theme |
| **Quick Toggle** | Running `shaya` again shows or hides the window, see [OVERLAY_GUIDE](docs/OVERLAY_GUIDE.md#toggle-shortcut) |
| **Privacy** | BYOK (bring your own key): no account and no Shaya servers. Requests go directly to the provider you choose or to a server you run, everything else stays on your machine |
| **Models** | Pick from the built-in list or enter any model ID. A text model can pass images to a model of any cloud provider |
| **Stealth Mode** | Wayland overlay. Hiding from screen capture depends on the compositor, see [OVERLAY_GUIDE](docs/OVERLAY_GUIDE.md) |

## Providers

Requests go straight from Shaya to the provider, with your own key.

| Provider | Chat | Speech-to-text |
|---|---|---|
| Groq | yes | yes |
| OpenAI | yes | yes |
| Anthropic | yes | no |
| OpenAI-compatible server | yes | no |

Voice capture, meetings and Live Assistant need speech-to-text, so they take a Groq or OpenAI key. Groq is recommended for STT and fast responses.

### Local models

Choose OpenAI-compatible as the provider in Settings and enter the server URL. The key is optional, and the model list comes from the server.

| Server | URL |
|---|---|
| llama.cpp | `http://127.0.0.1:8080/v1`, the default |
| Ollama | `http://127.0.0.1:11434/v1` |
| LM Studio | `http://127.0.0.1:1234/v1` |
| vLLM | `http://127.0.0.1:8000/v1` |

Screenshots reach a local model when it reads images. For llama.cpp that means a server started with `--mmproj`, or a model loaded with `-hf` that ships one. For a text-only model, turn off Reads Images in Settings and screenshots go to the image model of a cloud provider.

## Agents over MCP

`shaya mcp` runs Shaya as an MCP server on stdin and stdout. The agent starts it. Its tools:

| Tool | What it does |
|---|---|
| `context_search` | Finds words in conversations, meeting transcripts and analysis, notes and memory |
| `context_read` | Opens a source by its ID |
| `context_list` | Lists sources by date |
| `memory_propose` | Proposes a memory entry, or a change to one against the revision the agent read |
| `capture_screen` | Takes a screenshot through the running overlay |

Search, reading and proposals work without the overlay. A proposal waits in the Memory section, where you accept, edit or reject it; search marks it as proposed until then. The first screenshot of a project asks you: once, until Shaya restarts, or always for the project. After that Shaya shows a short notice on every capture. Settings, Projects takes the permanent permission back.

An agent reads a project only while its MCP access is on. Turn it on in Settings, Projects, and copy the command for your client from the same place, for example:

```bash
claude mcp add shaya -- shaya mcp
codex mcp add shaya-work -- shaya mcp --project Work
```

Checked with Claude Code 2.1.337 and Codex 0.174.0. Without `--project` the server reads Personal, and `--include-personal` adds Personal to the named projects. Access is checked on every call, so turning it off takes effect at once. The agent may send what it reads to its AI provider.

## Roadmap

Shaya's own agent. It will run a task in steps over the same memory, with the tools MCP gives other agents today and work in a project folder. Cloud or local model.

## ✦ Installation

### AppImage

Download `Shaya-*-x86_64.AppImage` from [Releases](https://github.com/AshBuk/Shaya/releases/latest) and put it on your `PATH` as `shaya`, so the shortcut command stays the same:

```bash
install -m755 Shaya-*-x86_64.AppImage ~/.local/bin/shaya
```

The AppImage carries update information for AppImageUpdate.

### Arch Linux [AUR](https://aur.archlinux.org/packages/shaya)

```bash
yay -S shaya
```

### Fedora [COPR](https://copr.fedorainfracloud.org/coprs/ashbuk/shaya/)

```bash
sudo dnf copr enable ashbuk/shaya
sudo dnf install shaya
```

Audio and screenshots use system tools, listed in [CONTRIBUTING](CONTRIBUTING.md#system-tools-at-runtime). To build from source, see [CONTRIBUTING](CONTRIBUTING.md#build).

## Recording Other People

Tell the participants before you record a meeting or capture system audio. Laws differ by country, and some require consent from everyone on the call.

## Documentation

- [CONTRIBUTING](CONTRIBUTING.md): build, system tools, checks before a pull request
- [Overlay Guide](docs/OVERLAY_GUIDE.md): compositor setup and screen sharing

## ✦ Apache-2.0 [LICENSE](LICENSE)

---

Sharing with the community for privacy-conscious Linux users.

Link back to this repo and ⭐ it if it helped you.

[![Sponsor](https://img.shields.io/badge/Sponsor-💖-pink?style=for-the-badge&logo=github)](https://github.com/sponsors/AshBuk) [![PayPal](https://img.shields.io/badge/PayPal-00457C?style=for-the-badge&logo=paypal&logoColor=white)](https://www.paypal.com/donate/?hosted_button_id=R3HZH8DX7SCJG)
