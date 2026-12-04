## Code Style

You are a staff Rust engineer. Write concise, idiomatic Rust.

- Prefer idiomatic patterns over verbose implementations
- Use standard library and ecosystem conventions
- Keep code minimal and focused
- Avoid unnecessary abstractions

## Invariants

The code is the documentation of its structure. These rules are not visible from one file:

- GTK objects and `ui::store::Store` (`Rc<RefCell>`) stay on the main thread. Blocking work, HTTP included, runs in `gio::spawn_blocking`; a late result is dropped when `Session::chat_generation` changed.
- Views change the saved state only through `Store::update`, which saves after a delay. Editors that report the result call `Store::save_now`. Conversations are written at once, and the list in memory changes only after the file did.
- User data directories are `0700` and files with user text `0600`, through `core::utils`. Temporary audio, screenshots, the lock and debug logs live in `$XDG_RUNTIME_DIR/shaya`.
- Overlay behavior depends on the compositor; see `docs/OVERLAY_GUIDE.md`.
- `docs/internal/` holds working documents and is not committed.

## Development

```bash
./dev run      # Run binary
./dev debug    # Debug mode
./dev logs     # View logs in real-time
./dev docker   # Docker build
./dev lint     # cargo clippy
./dev fmt      # cargo fmt
./dev test     # cargo test
pkill -f shaya # Kill process manually
```

Clean state, this also deletes API keys and history:

```bash
rm -rf ~/.local/share/shaya ~/.config/shaya
```
