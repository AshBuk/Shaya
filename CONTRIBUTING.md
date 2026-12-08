# Contributing

Bug reports and pull requests are welcome. Before a larger change, open an issue so we can agree on the approach.

## Build

Install [Rust](https://rustup.rs) 1.89 or newer and the system libraries:

```bash
# Fedora
sudo dnf install gcc gtk4-devel libadwaita-devel gtk4-layer-shell-devel
# Arch
sudo pacman -S --needed base-devel gtk4 libadwaita gtk4-layer-shell
# Debian 13+, Ubuntu 25.10+
sudo apt install build-essential pkg-config libgtk-4-dev libadwaita-1-dev libgtk4-layer-shell-dev
```

Then:

```bash
git clone https://github.com/AshBuk/Shaya
cd Shaya
cargo build --release
./dev run
```

To install from source without a checkout, run `cargo install --locked --git https://github.com/AshBuk/Shaya`, and `cargo uninstall shaya` to remove it.

`./dev docker` opens a menu that builds in a container, with no Rust or GTK headers on the host. Files it writes to `target/` belong to root, so pick either the container or a local build for one checkout.

## System tools at runtime

Audio capture needs `pw-record` (PipeWire) or, as a fallback, `parecord` (PulseAudio). Meeting recordings are encoded with `opusenc` from opus-tools or, as a fallback, `ffmpeg`.

Screenshots use the tool of the desktop:

| Desktop | Display | Area | Full screen |
|---|---|---|---|
| Hyprland, Sway | Wayland | `slurp` + `grim` | `grim` |
| GNOME | Wayland | XDG Desktop Portal | XDG Desktop Portal |
| KDE Plasma | Wayland | `spectacle -r` | `spectacle` |
| GNOME | X11 | `gnome-screenshot -a` | `gnome-screenshot` |
| KDE | X11 | `spectacle -r` | `spectacle` |
| Other | X11 | `gnome-screenshot` or `spectacle` | `gnome-screenshot`, `scrot` or `spectacle` |

On GNOME Wayland both buttons open the GNOME screenshot dialog through the portal, where the user picks the screen, a window or an area. A screenshot an agent asks for over MCP takes the whole screen without that dialog, since the user has already allowed it in Shaya.

## Running and debugging

`./dev debug` runs the release binary with `RUST_LOG=debug`, and `./dev logs` follows its output in `$XDG_RUNTIME_DIR/shaya/shaya.log`. Build first, both use `target/release/shaya`.

Only one instance runs at a time: starting the binary again shows or hides the window. To stop it, run `pkill -f shaya`.

To start from a clean state, remove `~/.config/shaya` and `~/.local/share/shaya`. This also deletes your API keys and history.

## Where Shaya keeps its files

| What | Where |
|---|---|
| Settings, API keys, prompts | `$XDG_CONFIG_HOME/shaya/settings.json` |
| Projects, conversations, notes, meeting transcripts and analysis, memory, the search index | `$XDG_DATA_HOME/shaya/shaya.db`, with `-wal` and `-shm` beside it |
| Meeting audio, and in `chunks/` its parts and their text until the transcription succeeds | `$XDG_DATA_HOME/shaya/meetings/`, one directory per meeting |
| Lock, capture socket, temporary audio and screenshots, debug log | `$XDG_RUNTIME_DIR/shaya/`, or `$XDG_CACHE_HOME/shaya/` without `XDG_RUNTIME_DIR` |

Directories are created with mode `0700` and files with user text with `0600`. The overlay and every `shaya mcp` process open the database on their own; SQLite in WAL mode orders their writes.

To try a change without touching your own data, point the variables at a scratch directory. The overlay and `shaya mcp` started with the same values share that database and capture socket. The Wayland socket is found through `XDG_RUNTIME_DIR`, so give its full path first; recording audio still needs your own `XDG_RUNTIME_DIR`.

```bash
export WAYLAND_DISPLAY=$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY
export XDG_DATA_HOME=/tmp/shaya-test/data XDG_CONFIG_HOME=/tmp/shaya-test/config XDG_RUNTIME_DIR=/tmp/shaya-test/run
mkdir -p -m 700 $XDG_RUNTIME_DIR
./target/release/shaya
```

## Before a pull request

CI runs these checks, and they must pass:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Clippy treats `unwrap()` and `expect()` as errors in CI, so handle the failure instead.

Commit subjects use `scope: short imperative subject` in lowercase, for example `chat: extract markdown parsing helpers`.

Overlay behavior depends on the compositor, so say in the pull request which compositor you tested on. See the [Overlay Guide](docs/OVERLAY_GUIDE.md) for compositor setup. On Hyprland, `scripts/test-stealth` checks the configuration.

## Checking the providers

These tests send real, billed requests with short replies and no retries, so CI does not run them. A provider without a key is skipped. `SHAYA_LIVE_AUDIO` points to a short WAV with speech that contains the word "test", and a `.opus` file with the same name is tried as well.

```bash
GROQ_API_KEY=... ANTHROPIC_API_KEY=... OPENAI_API_KEY=... SHAYA_LIVE_AUDIO=speech.wav \
  cargo test --lib live_providers -- --ignored --nocapture --test-threads=1
```

`SHAYA_SERVER_URL` points to an OpenAI-compatible server such as `http://127.0.0.1:8080/v1`, and `SHAYA_SERVER_KEY` holds its key if it was started with one. The test asks the first model the server lists, and the image question passes only when that model reads images.

## Reporting a bug

Include your distribution, compositor and the relevant part of `./dev logs`. Logs can contain your own text, so read them before posting.

## More

`./dev` runs the scripts in `scripts/`, listed in [scripts/README.md](scripts/README.md).
