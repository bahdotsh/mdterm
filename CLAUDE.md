# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

mdterm is a terminal-based Markdown viewer written in Rust. It renders Markdown files with syntax highlighting, styled formatting, and interactive navigation (scrolling, keyboard/mouse controls). When stdout is piped, it outputs plain styled text instead of the interactive TUI.

## Build Commands

```bash
cargo build              # debug build
cargo build --release    # release build
cargo run -- <file.md>   # run with a markdown file
cargo check              # type-check without building
cargo clippy             # lint
cargo fmt                # format code
cargo test               # run tests
```

## Architecture

Nineteen source files in `src/`:

- **main.rs** — Entry point. Uses `clap` for CLI arg parsing, handles stdin/file input, dispatches to viewer (TTY), piped output, or HTML export.
- **markdown.rs** — Stateful markdown renderer. Processes `pulldown-cmark` events into `(Vec<Line>, DocumentInfo)`. Handles syntax highlighting, math rendering (LaTeX→Unicode), image placeholders, line numbers, mermaid diagram rendering, and metadata tracking (headings, code blocks, slide breaks).
- **highlight.rs** — Finds `==highlight==` delimiter pairs in the parsed events, as pulldown-cmark doesn't support them. The renderer turns them into a background color.
- **label.rs** — Labels such as `TODO:`. `LabelSet` is the list of words, read from `[labels]` in the config file; each has a kind, which the theme colors, or a color of its own. `find()` returns the labels in the prose of the parsed events; the renderer gives their spans a background, collects the text after each in `DocumentInfo::reminders` and sets `Style::label` to its index there, which survives wrapping. The viewer uses it to find the line of each reminder (`collect_reminders()`).
- **definition.rs** — Guards the definition lists of pulldown-cmark, which takes any line starting with `:` as a definition. `mask()` swaps the colons without whitespace after them (`:::note`, `:emoji:`) for a one-byte placeholder before parsing; `unmask()` puts them back into the events, so event text must be read only after it.
- **ansi.rs** — ANSI escape sequences in the source. `strip()` takes them out before parsing and records where SGR sequences change colors and attributes; the renderer applies those by source offset. Offsets that go back to the file (task checkboxes) are mapped with `original_offset()`.
- **style.rs** — Data types (`Style`, `StyledSpan`, `Line`, `LineMeta`, `DocumentInfo`) and word-wrapping logic. `LineMeta` tracks heading/code-block/slide metadata through wrapping. `Line::source` is the range of source file lines a rendered line shows, set in markdown.rs and kept by wrapping; it is None for lines the renderer adds. Tables and diagrams (`Line::is_grid()`) are never wrapped with `Overflow::Scroll`, which the viewer uses to scroll them sideways; piped and HTML output use `Overflow::Fit`.
- **viewer.rs** — Interactive TUI with multiple view modes (Normal, Search, TOC, LinkPicker, Reminders, FuzzyHeading, FilePicker, Help). Supports slide mode, auto-reload on file changes (via notify crate), multi-file switching, clipboard operations, regex search, overlay panels, and image rendering. Lines from wide tables and diagrams are longer than the display: `render_frame()` draws the part at `h_shift()`, and mouse columns are mapped back with it.
- **keymap.rs** — Configurable key bindings. `KeyMap::translate()` runs before the key handlers in viewer.rs and turns a key from `[keybindings]` into the built-in key for the same action, so handlers match on built-in keys only. A new key in a handler must also be listed in `BINDINGS`. Help and hints get their key labels from here.
- **diff.rs** — Changes since the file was opened. `changes()` compares the source lines, and `mark()` finds the rendered lines that show them through `Line::source`. `shown_lines()` tells which source lines are on screen, so that a deletion is only marked if the text could be seen. The viewer keeps the content to compare with in `baseline`, marks the left border in `render_frame()`, and updates the marks in `finalize_layout()`.
- **file_picker.rs** — File picker model. Discovers Markdown files on a background thread (streamed over `mpsc`, drained by `poll()` on each event-loop tick), scores them with fuzzy subsequence matching, and tracks selection. Also converts paths for display (sanitized) and for opening (exact).
- **picker_overlay.rs** — Draws the file picker overlay.
- **screen.rs** — Frame output. `render_frame()` draws a complete frame into memory; `Screen::present()` replays it onto a cell grid and writes only the cells that changed since the last frame, so terminals without synchronized output don't flicker. Frames with image escapes (Kitty, iTerm2, Sixel, Terminology) are sent as is, so render code may only emit escapes that `Grid::parse()` knows. Render code counts columns from the left edge of the frame; `present()` shifts the output for `--center`, so position everything with `MoveTo`. A tab takes one column, like other control characters; `expand_tabs()` in viewer.rs aligns those in the document.
- **theme.rs** — Two complete themes (dark/light) with 50+ color fields including overlay, math, image, and line number colors. `with_overrides()` applies a user theme file on top; new color fields must also be listed in `color_fields!`.
- **config.rs** — Loads `~/.config/mdterm/config.toml` for persistent settings (theme, line_numbers, width, center, theme_dark, theme_light, keybindings, labels) and reads custom theme files from the `themes/` folder next to it.
- **export.rs** — HTML export with inline CSS matching the current theme.
- **image.rs** — Terminal image rendering with several protocols: Kitty (ID-based upload/placement), Kitty with Unicode placeholders (inside tmux), iTerm2 (inline image sequences), Sixel, Terminology, and a Unicode half-block fallback. `detect_protocol()` picks one from the environment; `MDTERM_IMAGE_PROTOCOL` overrides it. Fetches images on background threads via `std::sync::mpsc` (non-blocking — `start_fetch()` spawns a thread per URL, `poll_completed()` drains results each event-loop tick). Also handles downscaling, caching, and terminal cell metric detection.
- **json.rs** — JSON file viewer. Parses JSON and renders it with semantic coloring (keys, strings, numbers, booleans, nulls) and indented structure.
- **diagram.rs** — Mermaid flowchart parser and ASCII art renderer. Supports node shapes (rect, rounded, diamond, circle), edge labels, topological layering, and barycenter layout optimization.

**Data flow:** markdown text → `pulldown-cmark` events → `Renderer` (markdown.rs) → `(Vec<Line>, DocumentInfo)` → `wrap_lines` (style.rs) → terminal/HTML output

## Key Dependencies

- **pulldown-cmark 0.13** — CommonMark parser (events/AST, math and definition list support)
- **crossterm 0.28** — Terminal control (raw mode, colors, events)
- **syntect 5** — Syntax highlighting for code blocks
- **clap 4** — CLI argument parsing
- **regex 1** — Regex search support
- **open 5** — Open URLs in browser (link picker)
- **serde + toml** — Config file parsing
- **dirs 5** — Platform config directory lookup
- **image 0.25** — Image loading and processing (PNG, JPEG, GIF, WebP, BMP, ICO, TIFF)
- **libc 0.2** — Unix FFI for terminal cell pixel metrics (ioctl TIOCGWINSZ)
- **base64 0.22** — Base64 encoding for image protocol escape sequences
- **ureq 3** — Pure-Rust HTTP client for fetching remote images (replaces shelling out to `curl`)
- **serde_json 1** — JSON parsing for the JSON file viewer
- **similar 3** — Line diff for the marks of changes after a reload
- **notify 7** — Cross-platform filesystem watcher (inotify/FSEvents/kqueue) for auto-reload

## Rust Edition

Uses Rust edition 2024 (requires rustc 1.85+).
