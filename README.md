# mdterm

A terminal-based Markdown viewer written in Rust. Renders Markdown files with syntax highlighting, styled formatting, and interactive navigation.

## Screenshots

| | |
|---|---|
| ![Demo](screenshots/demo.png) | ![Light Theme](screenshots/light.png) |
| ![Math Rendering](screenshots/math.png) | ![Mermaid Diagrams](screenshots/mermaid.png) |
| ![Search](screenshots/search.png) | ![File Picker](screenshots/file-picker.png) |

## Features

- **Interactive TUI** — Scroll, navigate with keyboard and mouse
- **Syntax highlighting** — Code blocks highlighted via syntect (base16-ocean.dark / InspiredGitHub themes)
- **Rich formatting** — Headings, bold, italic, strikethrough, `==highlight==`, lists, definition lists (`: definition` below a term), blockquotes, tables, task checkboxes you can click to tick
- **Labels** — `TODO:`, `FIXME:`, `LATER:` and `WONTFIX:` stand out with a background color; add your own words in the config file
- **Reminders** — Press `r` to list the labels of a document with the text after them, and jump to one
- **Inline images** — Renders images in the terminal via the Kitty, iTerm2, Sixel or Terminology protocol, with a Unicode half-block fallback. Works inside tmux; see [Images](#images)
- **Clickable links** — OSC 8 hyperlinks in supporting terminals
- **In-document search** — `/` to search with regex support, `n`/`N` to jump between matches
- **Table of contents** — Press `o` to browse and jump to any heading
- **File picker** — Start in a directory, search all nested Markdown files, and reopen it with `p`
- **Fuzzy heading search** — Press `:` to filter headings by name
- **Heading jumps** — `[` / `]` to jump between sections
- **Local file links** — Click or select relative markdown links to navigate between files, with `Backspace` to go back
- **Link picker** — Press `f` to list all links, type a number to open in browser
- **Click-to-copy** — Click any heading section, list, or code block to copy it; `Y` copies full document, `c` copies nearest code block
- **Mermaid diagrams** — Visual rendering of flowcharts/graphs in the terminal with box-drawing characters
- **Math rendering** — LaTeX to Unicode: `$\alpha + \beta$` renders as `α + β`
- **Frontmatter** — YAML (`---`) and TOML (`+++`) blocks at the top of a file render as colored keys and values. A file whose first line is a `---` rule or slide separator needs a blank line after it, or the text up to the next `---` is read as frontmatter
- **Slide mode** — `--slides` treats `---` as slide separators for terminal presentations
- **Auto-reload** — Automatically detects file changes and reloads (via inotify/FSEvents/kqueue)
- **Change marks** — After a reload, the left border shows what changed since you opened the file; `{` / `}` jump between the changes. See [Changes](#changes)
- **Stdin support** — Pipe markdown from any command: `curl ... | mdterm`
- **ANSI colors** — Colors and text attributes from escape sequences in the input are kept, so colored command output stays colored: `git log --color | mdterm`. Other escape sequences are dropped
- **Multiple files** — `mdterm a.md b.md`, switch with `Tab` / `Shift+Tab`
- **HTML export** — `--export html` outputs themed, self-contained HTML
- **Dark/light themes** — Toggle with `t`, or set via `--theme` / config file
- **Line numbers** — Toggle with `l` for code blocks
- **Config file** — `~/.config/mdterm/config.toml` for persistent preferences
- **Custom key bindings** — Rebind any action in the config file
- **Word wrapping** — Responsive re-wrapping on terminal resize
- **Wide tables and diagrams** — Scroll sideways instead of wrapping or cutting them off
- **JSON viewer** — Render JSON files with syntax-colored keys, values, and structure; collapse and expand nodes, or switch to a graph view
- **Pipe-friendly** — Outputs plain styled text when stdout is piped

## Installation

With Cargo, from [crates.io](https://crates.io/crates/mdterm) (requires Rust 1.85+):

```bash
cargo install mdterm
```

Or download a prebuilt binary for Linux, macOS or Windows from the [releases page](https://github.com/bahdotsh/mdterm/releases).

To install from a checkout of this repository:

```bash
cargo install --path .
```

## Usage

```bash
mdterm                              # pick a Markdown file from the current directory
mdterm README.md                    # view a file
mdterm docs/                        # pick a Markdown file from a directory
mdterm a.md b.md                    # multiple files (Tab to switch)
mdterm data.json                    # view a JSON file
cat README.md | mdterm              # read from stdin
mdterm --slides deck.md             # slide mode
mdterm --export html doc.md > out.html  # export to HTML
mdterm --theme light README.md      # light theme
mdterm -l README.md                 # line numbers in code blocks
mdterm -w 100 -c README.md          # at most 100 columns wide, centered
git log --color | mdterm            # keep the colors of command output
```

When piped, mdterm outputs styled text without the interactive viewer:

```bash
mdterm README.md | less -R
```

## Controls

These are the default keys. Most can be changed in the [config file](#key-bindings).

### Navigation

| Key | Action |
|-----|--------|
| `j` / `Down` | Scroll down one line |
| `k` / `Up` | Scroll up one line |
| `Left` / `Right` (or `<` / `>`) | Scroll wide tables and diagrams sideways |
| `Space` / `Page Down` | Page down |
| `b` / `Page Up` | Page up |
| `d` / `u` (or `Ctrl+d` / `Ctrl+u`) | Half-page down / up |
| `g` / `Home` | Jump to top |
| `G` / `End` | Jump to bottom |
| `[` / `]` | Previous / next heading |
| `{` / `}` | Previous / next change since the file was opened |
| `Backspace` | Go back (after following a local file link) |
| Mouse scroll | Scroll up/down, or sideways with a horizontal wheel or trackpad |
| Click / drag scrollbar | Jump to a position / scroll through the document |

### Search

| Key | Action |
|-----|--------|
| `/` | Open search (supports regex) |
| `Enter` | Execute search |
| `n` / `N` | Next / previous match |
| `Esc` | Clear search |

### Features

| Key | Action |
|-----|--------|
| `o` | Table of contents overlay |
| `p` | File picker |
| `:` | Fuzzy heading search |
| `f` | Link picker (open URLs / follow local links) |
| `r` | Reminders (list labels such as `TODO:` and jump to one) |
| `x` | Clear the marks of changes |
| `t` | Toggle dark/light theme |
| `l` | Toggle line numbers in code blocks |
| Drag | Select text; copies to clipboard on release (`Esc` clears the highlight) |
| Click heading | Copy heading section to clipboard |
| Click list | Copy entire list to clipboard |
| Click code block | Copy code block to clipboard |
| Click checkbox | Tick or untick a task, and save the change to the file |
| Click link | Open a URL in the browser, or follow a local file link |
| `Y` | Copy entire document to clipboard |
| `c` | Copy nearest code block to clipboard |
| `m` | Toggle mouse capture (hand the mouse back to the terminal) |
| `Tab` / `Shift+Tab` | Switch between files |
| `Ctrl+L` | Redraw the screen |
| `h` / `?` / `F1` | Help screen, with version and project links |
| `q` / `Ctrl+C` | Quit |

### Changes

When a file changes on disk, for example because an editor or an AI agent writes to it, mdterm reloads it and marks what changed in the left border:

- `┃` is next to lines that were added or modified. A paragraph is marked as a whole.
- `╿` is next to the line below deleted text, or `╽` next to the last line if the text was at the end.

Changes that can't be seen, such as those of comments, link definitions, blank lines or trailing spaces, are not marked. A blank line that splits a paragraph in two isn't either.

The marks add up over several reloads, as the file is compared with what it was when you opened it. `x` clears them, and later changes are compared with the file as it is then. Opening another file also clears them. Checkboxes you tick in mdterm are not marked, and neither are changes in JSON files. The color is `change_marker` in a theme.

### File Picker

When launched without file arguments, mdterm opens a file picker rooted at the current directory. Passing a directory path opens the picker at that directory. Type to search across all nested `.md` and `.markdown` paths; the query is matched as a fuzzy subsequence, so a path like `hello/world/a.md` can be found with `hellrlda.md`.

The directory is scanned in the background. Hidden directories (except `.github`), `node_modules` and Cargo `target` directories are skipped, and the scan stops at 50,000 files or 200,000 directories.

| Key | Action |
|-----|--------|
| Type text | Search Markdown files |
| `Up` / `Down`, `Ctrl+P` / `Ctrl+N` | Select previous / next file |
| `Page Up` / `Page Down` | Move by page |
| `Home` / `End` | Jump to first / last result |
| `Enter` | Open selected file |
| `Ctrl+U` | Clear search |
| `F5` | Refresh file list |
| `Esc` | Close picker, or quit if no file is open yet |

### Slide Mode (`--slides`)

| Key | Action |
|-----|--------|
| `Right` / `Space` / `l` / `j` / `Down` / `Page Down` | Next slide |
| `Left` / `b` / `h` / `k` / `Up` / `Page Up` | Previous slide |
| `<` / `>` | Scroll wide tables and diagrams sideways |
| `g` / `Home` | First slide |
| `G` / `End` | Last slide |
| `{` / `}` | Slide with the previous / next change |
| `x` | Clear the marks of changes |

The lists of a document (contents, links, reminders) are not available in slide mode.

### JSON Viewer

A `.json` file opens as a tree, with one node selected.

| Key | Action |
|-----|--------|
| `j` / `k` (or `Down` / `Up`) | Select the next / previous node |
| `Enter` / `Space` | Collapse or expand the selected node |
| `l` / `Right` | Expand the selected node |
| `h` / `Left` | Collapse the selected node |
| `L` / `H` | Expand / collapse all nodes |
| `D` | Switch between the tree and the graph view |

Here `h` collapses a node, so the help screen is on `?` and `F1`.

## Configuration

Create `~/.config/mdterm/config.toml`:

```toml
theme = "dark"          # "dark" or "light"
line_numbers = false     # show line numbers in code blocks
width = 0               # maximum display width (0 = terminal width)
center = false          # center the view when the terminal is wider than width
# theme_dark = "github-dark"    # custom theme file for dark mode
# theme_light = "github-light"  # custom theme file for light mode
```

CLI flags override config file settings.

The config directory is the first of these that contains a `config.toml`:

1. `$XDG_CONFIG_HOME/mdterm`, if `XDG_CONFIG_HOME` is set to an absolute path
2. `~/.config/mdterm`, on all platforms
3. `~/Library/Application Support/mdterm` on macOS, `%APPDATA%\mdterm` on Windows

### Key Bindings

The `[keybindings]` table sets the keys for an action, as one key or a list. For example, to move with the Colemak home row:

```toml
[keybindings]
scroll_down = ["n", "down"]
scroll_up = ["e", "up"]
next_match = "k"
prev_match = "K"
```

- The keys you list replace the action's default keys, so include `"down"` to keep the arrow key. Actions you leave out keep their defaults, and `[]` disables an action.
- A key you assign no longer runs the action that had it by default. Above, `n` was "next match", so that gets a new key. The help screen shows the keys in effect.
- A key is a character (`n`, `G`, `?`) or one of `up`, `down`, `left`, `right`, `home`, `end`, `pageup`, `pagedown`, `space`, `enter`, `tab`, `backspace`, `delete`, `insert` and `f1` to `f12`. Put `ctrl+`, `alt+` or `shift+` in front for modifiers, as in `ctrl+x` or `alt+enter`.
- `Esc` and `Ctrl+C` can't be changed. Neither can the keys for typing in the search, heading and file picker inputs, or `Enter` in lists.

| Where | Actions |
|-------|---------|
| Movement | `scroll_down`, `scroll_up`, `scroll_left`, `scroll_right`, `half_page_down`, `half_page_up`, `page_down`, `page_up`, `top`, `bottom`, `prev_heading`, `next_heading`, `prev_change`, `next_change` |
| Files | `next_file`, `prev_file`, `back`, `file_picker` |
| Search and lists | `search`, `next_match`, `prev_match`, `toc`, `links`, `reminders`, `fuzzy_heading` |
| Other | `help`, `clear_changes`, `copy_document`, `copy_code`, `toggle_theme`, `toggle_line_numbers`, `toggle_mouse`, `redraw`, `quit` |
| Slide mode | `next_slide`, `prev_slide`; `scroll_down`, `scroll_up` and the page actions also change slides |
| JSON | `json_toggle`, `json_expand`, `json_collapse`, `json_expand_all`, `json_collapse_all`, `json_graph` |

Unknown actions, invalid keys and keys assigned twice are reported on stderr and ignored.

### Labels

A label is a word followed by a colon, such as `TODO:`. It is shown on a background color, so that notes to yourself stand out. The built-in words are `TODO`, `FIXME`, `LATER` and `WONTFIX`. The `[labels]` table changes them:

```toml
[labels]
HACK = "fixme"      # a new word, with the color of a kind
BUG = "#ff5555"     # a new word, with a color of its own
TODO = "note"       # another kind for a built-in word
LATER = false       # no longer a label
```

- The kinds are `todo`, `fixme`, `note` and `muted`. Their colors come from the theme, as `label_todo_bg`, `label_fixme_bg`, `label_note_bg` and `label_muted_bg`, with `label_fg` for the text. A color of your own needs the leading `#` and is the same in every theme; its text is black or white, whichever is easier to read.
- A word must be written exactly as in the table, upper case included, with the colon right after it: `todo:`, `TODO` and `TODO :` are not labels. Neither is a word that is the end of a longer one, like `MYTODO:`.
- A word can have letters, digits, `-` and `_`.
- Code, URLs and the alternative text of images have no labels.
- `labels = false` in place of the table, or `--no-labels`, turns labels off.
- `r` lists the labels of the document. `Enter` jumps to the selected one.

Invalid entries are reported on stderr and ignored.

### Images

mdterm picks the image protocol from the terminal it runs in:

| Protocol | Terminals |
|----------|-----------|
| Kitty | Kitty, Ghostty, WezTerm, Konsole |
| iTerm2 | iTerm2 |
| Sixel | foot, mlterm, mintty, Contour |
| Terminology | Terminology |
| Half blocks | Everything else |

Inside tmux, the Kitty and iTerm2 protocols need `set -g allow-passthrough on` in `tmux.conf`. Without it, mdterm uses Sixel if tmux is 3.3 or newer and has `allow-sixel-images` on, and half blocks otherwise.

To choose the protocol yourself, set `MDTERM_IMAGE_PROTOCOL` to `kitty`, `kitty-unicode` (the Kitty protocol as used inside tmux), `iterm2`, `sixel`, `terminology` or `halfblock`.

### Custom Themes

`theme_dark` and `theme_light` name a file in the `themes` folder of the config directory, without the `.toml` extension. For example, `theme_dark = "dracula"` loads `themes/dracula.toml`. Ready-made themes are in this repository's [`themes`](themes) folder; copy the ones you want into place.

A theme file sets colors as 6-digit hex values, with an optional leading `#`:

```toml
bg = "#282a36"
h1 = "#ff79c6"
syntect_theme = "base16-mocha.dark"  # syntax highlighting in code blocks
```

Any key you leave out keeps its built-in color. See a sample theme for all color keys. `syntect_theme` accepts `InspiredGitHub`, `Solarized (dark)`, `Solarized (light)`, `base16-eighties.dark`, `base16-mocha.dark`, `base16-ocean.dark` or `base16-ocean.light`.

Unreadable files, unknown keys and invalid values are reported on stderr, and the built-in colors are used in their place.

## CLI Reference

```
mdterm [OPTIONS] [FILES]...

Arguments:
  [FILES]...               Markdown file(s) to view, or a directory to pick from

Options:
  -T, --theme <THEME>      Theme: dark or light
  -w, --width <WIDTH>      Maximum display width (0 = terminal width) [aliases: --max-width]
  -c, --center             Center the view when the terminal is wider than the display width
      --no-center          Don't center the view, if the config file does
  -s, --slides             Slide mode (--- as slide separators)
  -l, --line-numbers       Show line numbers in code blocks
      --export <FORMAT>    Export format (html)
      --no-color           Disable colors
      --no-labels          Don't highlight labels such as TODO:
  -h, --help               Print help
  -V, --version            Print version

Project: https://github.com/bahdotsh/mdterm
Issues:  https://github.com/bahdotsh/mdterm/issues
```

## Building

```bash
cargo build --release
```

## Demo

![Demo](demo.gif)

## License

MIT
