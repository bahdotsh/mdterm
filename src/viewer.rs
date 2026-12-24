use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute, queue,
    style::{Attribute, Color, Print, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode, size,
    },
};

use unicode_width::UnicodeWidthStr;

use crate::diff::{self, Change, Mark};
use crate::file_picker::{FilePickerState, listed_path, openable_path, sanitize_for_terminal};
use crate::keymap::{Action, Context, KeyMap};
use crate::label::LabelSet;
use crate::markdown::{RenderOptions, SyntectRes};
use crate::screen::{Area, Screen};
use crate::style::{
    DocumentInfo, Line, LineMeta, Overflow, Reminder, Style, StyledSpan, slice_columns,
    wrap_lines_with,
};
use crate::theme::Theme;

// ── Public API ──────────────────────────────────────────────────────────────

pub struct ViewerOptions {
    /// Files to view. If empty, `initial_content` came from stdin.
    pub files: Vec<String>,
    pub initial_content: String,
    pub filename: String,
    pub theme: Theme,
    /// The theme `t` switches to.
    pub alternate_theme: Theme,
    pub slide_mode: bool,
    pub line_numbers: bool,
    pub labels: LabelSet,
    pub width_override: Option<usize>,
    /// Center the frame when the terminal is wider than the display width.
    pub center: bool,
    pub keys: KeyMap,
    /// Start with a file picker for this directory and no document.
    pub picker_root: Option<PathBuf>,
}

pub fn run(opts: ViewerOptions) -> io::Result<()> {
    let mut stdout = io::stdout();
    enable_raw_mode()?;
    execute!(stdout, EnterAlternateScreen, Hide, EnableMouseCapture)?;
    let _guard = TerminalGuard;

    let (cols, rows) = size()?;
    let mut state = ViewerState::new(opts, cols, rows);
    state.rebuild();

    loop {
        let old_offset = state.offset;
        let max_offset = state.max_offset();
        state.offset = state.offset.min(max_offset);
        if state.offset != old_offset {
            state.dirty = true;
        }

        // Expire toast before rendering so it doesn't show for an extra frame
        if let Some((_, t)) = &state.toast
            && t.elapsed() >= Duration::from_secs(1)
        {
            state.toast = None;
            state.dirty = true;
        }

        if state.dirty {
            let mut prelude = Vec::new();
            clear_image_placements(&mut prelude, &mut state)?;
            let mut frame = Vec::new();
            render_frame(&mut frame, &mut state)?;
            let area = state.area();
            state.screen.present(&mut stdout, &prelude, &frame, area)?;
            state.dirty = false;
        }

        // Poll for completed background fetches (raw images)
        let new_fetches = state.image_cache.poll_completed();

        // Poll for completed pre-renders (resize/encode done in background)
        let new_renders = state.image_cache.poll_pre_rendered();

        // When new raw images arrive, adjust layout and queue pre-rendering
        if new_fetches {
            let cw = state.content_width();
            let bg = crate::image::color_to_rgb(state.theme.bg);
            state.image_cache.queue_all_pre_renders(cw, bg);
            state.finalize_layout();
            state.dirty = true;
        }

        // Dispatch pending URLs as background fetches (concurrency cap is in ImageCache)
        while let Some(url) = state.pending_image_urls.pop_front() {
            if !state.image_cache.start_fetch(&url) {
                // Cap reached — put the URL back and stop dispatching
                state.pending_image_urls.push_front(url);
                break;
            }
        }

        // If new images or pre-renders arrived, loop back to render immediately.
        if new_fetches || new_renders {
            if new_renders {
                state.dirty = true;
            }
            continue;
        }

        // Take over files found by the picker's background scan
        if let Some(picker) = state.file_picker.as_mut()
            && picker.poll()
            && state.mode == ViewMode::FilePicker
        {
            state.dirty = true;
            continue;
        }

        // Check for file change notifications (inotify/FSEvents/kqueue)
        if state.poll_file_changes() {
            state.dirty = true;
            continue;
        }

        let timeout = if state.drag_autoscroll != 0 {
            // Autoscroll cadence while a selection drag is held past a viewport
            // edge. Checked first: it is an active interaction, so it outranks
            // the toast timer below.
            state
                .autoscroll_due
                .saturating_duration_since(Instant::now())
        } else if let Some((_, t)) = &state.toast {
            // Sleep only until the toast expires
            Duration::from_secs(1).saturating_sub(t.elapsed())
        } else if state.image_cache.has_in_flight()
            || state
                .file_picker
                .as_ref()
                .is_some_and(FilePickerState::is_scanning)
        {
            // Check for completions frequently while fetches are in flight
            Duration::from_millis(50)
        } else if state.fast_scrolling {
            Duration::from_millis(50)
        } else if state.file_watcher.is_some() {
            // crossterm::event::poll only watches the terminal fd, not our
            // notify mpsc channel, so we need periodic wakeups to drain it.
            Duration::from_millis(200)
        } else {
            Duration::from_secs(3600)
        };

        if event::poll(timeout)? {
            let ev = event::read()?;
            let mut quit = handle_event(&mut state, ev);

            // Coalesce pending events: drain all queued events before rendering
            // so rapid scrolling produces one frame instead of dozens
            let mut coalesced = false;
            while !quit && event::poll(Duration::ZERO)? {
                let ev = event::read()?;
                quit = handle_event(&mut state, ev);
                coalesced = true;
            }

            state.fast_scrolling = coalesced;

            if quit {
                break;
            }

            // A pointer moving past the edge keeps `poll` from ever timing out,
            // so a due autoscroll step has to run here as well.
            if Instant::now() >= state.autoscroll_due && state.step_drag_autoscroll() {
                state.dirty = true;
            }
        } else {
            // Extend the selection while the pointer sits past a viewport edge.
            // Runs before the fast_scrolling reset so autoscroll keeps its
            // cadence instead of being treated as an idle tick.
            if state.step_drag_autoscroll() {
                state.dirty = true;
                continue;
            }
            // No events pending — clear fast_scrolling so images render
            if state.fast_scrolling {
                state.fast_scrolling = false;
                state.dirty = true;
            }
            // Check for file changes on timeout
            if state.poll_file_changes() {
                state.dirty = true;
                continue;
            }
        }
    }

    Ok(())
}

pub fn print_lines(lines: &[Line]) {
    let mut stdout = io::stdout();
    for line in lines {
        if let LineMeta::Image {
            ref url,
            ref alt,
            row,
            ..
        } = line.meta
        {
            if row == 0 {
                let _ = write!(
                    stdout,
                    "\x1b[38;2;166;227;161m\x1b[2m[img: {}] ({})\x1b[0m",
                    alt, url
                );
            } else {
                continue;
            }
        } else {
            for span in &line.spans {
                let _ = write_span(&mut stdout, span, None);
            }
        }
        let _ = writeln!(stdout);
    }
}

pub fn print_lines_plain(lines: &[Line]) {
    let mut stdout = io::stdout();
    for line in lines {
        if let LineMeta::Image {
            ref url,
            ref alt,
            row,
            ..
        } = line.meta
        {
            if row == 0 {
                let _ = write!(stdout, "[img: {}] ({})", alt, url);
            } else {
                continue;
            }
        } else {
            for span in &line.spans {
                let _ = write!(stdout, "{}", span.text);
            }
        }
        let _ = writeln!(stdout);
    }
}

// ── Terminal guard ──────────────────────────────────────────────────────────

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            Print("\x1b]22;default\x07"),
            DisableMouseCapture,
            Show,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
    }
}

// ── View modes ──────────────────────────────────────────────────────────────

#[derive(PartialEq, Copy, Clone, Debug)]
enum ViewMode {
    Normal,
    Search,
    Toc,
    LinkPicker,
    Reminders,
    FuzzyHeading,
    FilePicker,
    Help,
}

impl ViewMode {
    /// Modes where the user is typing free-form text; single-letter bindings
    /// like `?` or `h` must be passed through as input, not intercepted.
    fn accepts_text_input(self) -> bool {
        matches!(
            self,
            ViewMode::Search | ViewMode::FuzzyHeading | ViewMode::FilePicker
        )
    }
}

// ── Scrollbar ───────────────────────────────────────────────────────────────

/// Position of the scrollbar thumb. Rows count from the top of the content area.
///
/// Used for drawing and for mouse input, so that what the pointer grabs is what
/// is on screen.
#[derive(Copy, Clone, Debug, PartialEq)]
struct Scrollbar {
    thumb_start: usize,
    thumb_size: usize,
    /// Highest possible `thumb_start`.
    track_range: usize,
    max_offset: usize,
}

impl Scrollbar {
    /// Returns `None` if all lines fit in the viewport.
    fn new(total: usize, viewport: usize, offset: usize) -> Option<Self> {
        if viewport == 0 || total <= viewport {
            return None;
        }
        let thumb_size = (viewport * viewport / total).max(1);
        let track_range = viewport - thumb_size;
        let max_offset = total - viewport;
        Some(Self {
            thumb_start: offset.min(max_offset) * track_range / max_offset,
            thumb_size,
            track_range,
            max_offset,
        })
    }

    fn thumb_contains(&self, row: usize) -> bool {
        (self.thumb_start..self.thumb_start + self.thumb_size).contains(&row)
    }

    /// The scroll offset that puts the top of the thumb on `thumb_start`.
    ///
    /// Rounds up because `new` rounds down: the thumb is then drawn on exactly
    /// the row asked for.
    fn offset_for(&self, thumb_start: usize) -> usize {
        if self.track_range == 0 {
            return 0;
        }
        (thumb_start.min(self.track_range) * self.max_offset).div_ceil(self.track_range)
    }
}

/// A scrollbar drag in progress.
#[derive(Copy, Clone, Debug)]
struct ScrollbarDrag {
    /// Row within the thumb that the pointer holds.
    grab: usize,
    /// Terminal row of the last event. One thumb row stands for many lines, so
    /// motion within a row must not move the document.
    row: u16,
}

// ── Mouse selection ─────────────────────────────────────────────────────────

/// Time between autoscroll steps while a drag is held past a viewport edge.
const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(40);

/// An in-progress or completed mouse text selection.
///
/// Positions are `(wrapped_line_index, char_offset)` — document-relative, not
/// screen-relative, so scrolling mid-drag extends the selection instead of
/// corrupting it. Re-wrapping invalidates the line indices, so `rebuild()` and
/// every other layout-changing action clears the selection.
#[derive(Clone, Copy, Debug)]
struct Selection {
    anchor: (usize, usize),
    cursor: (usize, usize),
    /// Terminal column of the press.
    ///
    /// The anchor's *row* goes stale the moment the view scrolls, which is why
    /// positions are stored document-relative — but the column never does. Keeping
    /// it lets a deferred click dispatch at exactly the cell it was pressed at,
    /// including the gutter rule that suppresses link hits in the left margin.
    anchor_col: u16,
    /// True between mouse-down and mouse-up.
    dragging: bool,
    /// True once the pointer has travelled far enough to count as a drag.
    ///
    /// Latched rather than recomputed from `anchor`/`cursor`, so a drag that
    /// wanders off and returns to its origin stays a drag instead of decaying
    /// back into a click that would run a click action.
    moved: bool,
}

impl Selection {
    fn new(pos: (usize, usize), anchor_col: u16) -> Self {
        Selection {
            anchor: pos,
            cursor: pos,
            anchor_col,
            dragging: true,
            moved: false,
        }
    }

    /// Whether `(line, col)` is far enough from the anchor to be a drag rather than a
    /// twitchy click.
    ///
    /// Mouse reporting is cell-granular, so without a threshold one cell of
    /// trackpad drift turns "click this code block to copy it" into "copy this
    /// one character". Any line change counts immediately; within a line the
    /// pointer has to clear a full cell. Measured in terminal columns, not
    /// characters, because a wide character spans two. A single character is
    /// still selectable — move out past the threshold and come back, since
    /// `moved` latches.
    fn exceeds_drag_threshold(&self, line: usize, col: u16) -> bool {
        line != self.anchor.0 || col.abs_diff(self.anchor_col) > 1
    }

    /// Anchor and cursor sorted into (start, end) so backwards drags work.
    fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }
}

/// Returns true when JSON navigation would consume letter keys (`h`/`H`).
fn json_nav_active(state: &ViewerState) -> bool {
    state
        .json_view
        .as_ref()
        .is_some_and(|jv| !jv.navigable.is_empty())
}

/// Single source of truth for "does this key toggle the help overlay?".
///
/// - `F1` — from any mode.
/// - `?`  — from any mode except text-input modes. Ctrl-guarded.
/// - `h` / `H` — only from Normal (to open) or Help (to close), Ctrl-guarded,
///   and yields to slide-mode and JSON navigation which bind `h` themselves.
fn is_help_toggle(
    code: KeyCode,
    modifiers: KeyModifiers,
    mode: ViewMode,
    slide_mode: bool,
    json_nav: bool,
) -> bool {
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    match code {
        KeyCode::F(1) => true,
        KeyCode::Char('?') if !ctrl => !mode.accepts_text_input(),
        KeyCode::Char('h') | KeyCode::Char('H') if !ctrl => match mode {
            ViewMode::Help => true,
            ViewMode::Normal => !slide_mode && !json_nav,
            _ => false,
        },
        _ => false,
    }
}

fn key_context(state: &ViewerState) -> Context {
    match state.mode {
        ViewMode::Normal if state.slide_mode => Context::Slides,
        ViewMode::Normal if state.json_view.is_some() => Context::Json,
        ViewMode::Normal => Context::Normal,
        ViewMode::Help => Context::Help,
        ViewMode::Toc => Context::Toc,
        ViewMode::LinkPicker => Context::Links,
        ViewMode::Reminders => Context::Reminders,
        ViewMode::Search | ViewMode::FuzzyHeading | ViewMode::FilePicker => Context::Text,
    }
}

// ── Viewer state ────────────────────────────────────────────────────────────

struct ViewerState {
    // File management
    files: Vec<String>,
    /// The document on screen, or `None` until one is picked at startup.
    current_file_idx: Option<usize>,
    /// Set if `files[0]` is the document read from stdin, which has no path.
    has_stdin: bool,
    /// The stdin document while another file is on screen.
    stdin_content: String,
    content: String,
    filename: String,

    // Changes since the file was opened
    /// The content that the document is compared with after a reload.
    baseline: String,
    /// Which lines of the baseline could be seen. Set by the first reload that
    /// follows it.
    baseline_shown: Vec<bool>,
    changes: Vec<Change>,
    change_marks: diff::Marks,
    /// Index into `change_marks.starts` of the change last jumped to. Not used
    /// in slide mode.
    current_change: Option<usize>,

    // Display
    theme: Theme,
    alternate_theme: Theme,
    wrapped: Vec<Line>,
    doc_info: DocumentInfo,
    offset: usize,
    /// Columns that wide tables and diagrams are scrolled to the right. Each one
    /// stops at its own right edge, see `h_shift()`.
    h_offset: usize,
    /// Columns the viewer draws on: those of the terminal, up to the display width.
    cols: u16,
    rows: u16,
    term_cols: u16,

    // Syntect resources (loaded once)
    syntect_res: SyntectRes,

    // Options
    slide_mode: bool,
    line_numbers: bool,
    labels: LabelSet,
    width_override: Option<usize>,
    center: bool,
    keys: KeyMap,

    // Mode
    mode: ViewMode,

    // Search
    search: SearchState,

    // TOC
    toc_entries: Vec<TocEntry>,
    toc_selected: usize,
    toc_scroll: usize,

    // Help overlay
    help_scroll: usize,
    help_return_mode: ViewMode,

    // Link picker
    link_entries: Vec<LinkEntry>,
    link_selected: usize,
    link_scroll: usize,

    // Reminders: the labels of the document, such as `TODO:`
    reminder_entries: Vec<ReminderEntry>,
    reminder_selected: usize,
    reminder_scroll: usize,

    // Fuzzy heading search
    fuzzy_input: String,
    fuzzy_selected: usize,
    fuzzy_scroll: usize,

    // File picker
    file_picker: Option<FilePickerState>,
    /// The viewer was started on a directory (given or the working directory),
    /// so `p` always returns to it.
    file_picker_root_fixed: bool,

    // Slide mode
    current_slide: usize,
    slide_boundaries: Vec<usize>, // wrapped line indices

    // File change notifications (inotify/FSEvents/kqueue)
    file_watcher: Option<notify::RecommendedWatcher>,
    file_change_rx: mpsc::Receiver<Result<notify::Event, notify::Error>>,
    file_change_tx: mpsc::Sender<Result<notify::Event, notify::Error>>,

    // Toast overlay with expiry time
    toast: Option<(String, std::time::Instant)>,

    // Image cache
    image_cache: crate::image::ImageCache,

    // Images not yet fetched; drained one-per-frame in the event loop
    pending_image_urls: std::collections::VecDeque<String>,

    // Scroll performance: skip expensive image rendering during rapid scroll
    fast_scrolling: bool,

    // Whether the display needs to be redrawn
    dirty: bool,

    // What the terminal shows, so that a redraw only writes what changed
    screen: Screen,

    // Whether the last frame placed images, which text does not overwrite on
    // terminals with the Kitty protocol
    images_on_screen: bool,

    // Whether mouse capture is currently enabled
    mouse_captured: bool,

    // Whether the cursor is currently over a clickable element (link or code block)
    cursor_on_clickable: bool,

    // Active mouse text selection, if any. Persists after mouse-up so the user
    // can see what was copied; cleared on the next click or any layout change.
    selection: Option<Selection>,

    // Direction of drag-driven autoscroll: -1 up, 0 none, 1 down. Set while a
    // selection drag is held above or below the content area.
    drag_autoscroll: i32,

    // When the next autoscroll step is due. Only meaningful while
    // `drag_autoscroll` is non-zero.
    autoscroll_due: Instant,

    // Terminal column of the most recent drag event, so autoscroll ticks can
    // recompute the selection cursor without a new mouse event.
    drag_col: u16,

    // Set while the scrollbar thumb is held with the mouse
    scrollbar_drag: Option<ScrollbarDrag>,

    // Pre-computed list content keyed by list_id (built from pre-wrap lines
    // so that word-wrapping doesn't introduce artificial line breaks).
    list_contents: std::collections::HashMap<usize, String>,

    // Navigation history for back navigation (file index + scroll offset)
    nav_history: Vec<(usize, usize)>,

    // Interactive JSON explorer state
    json_view: Option<crate::json::JsonViewState>,

    // Cached parsed JSON value (avoids re-parsing on every rebuild)
    cached_json: Option<serde_json::Value>,
}

#[derive(Clone)]
struct TocEntry {
    line_idx: usize,
    /// Wrapped-line index where this section ends (next same-or-higher-level heading, or EOF).
    section_end: usize,
    level: u8,
    text: String,
    /// Pre-extracted plain text content of this section (heading + body).
    content: String,
}

#[derive(Clone)]
#[allow(dead_code)]
struct LinkEntry {
    url: String,
    text: String,
}

/// A label in the document, with its text on one line.
#[derive(Clone, Debug, PartialEq)]
struct ReminderEntry {
    line_idx: usize,
    reminder: Reminder,
}

/// Longest text kept for a reminder; the overlay shows what fits of it.
const REMINDER_TEXT_CHARS: usize = 240;

/// Finds the line each label of the document starts on.
fn collect_reminders(lines: &[Line], reminders: &[Reminder]) -> Vec<ReminderEntry> {
    let mut line_of = vec![None; reminders.len()];
    for (line_idx, line) in lines.iter().enumerate() {
        for label in line.spans.iter().filter_map(|span| span.style.label) {
            // Wrapping can split a label, which then starts on the first line
            if let Some(first) = line_of.get_mut(label) {
                first.get_or_insert(line_idx);
            }
        }
    }
    reminders
        .iter()
        .zip(line_of)
        .filter_map(|(reminder, line_idx)| {
            let text = reminder.text.split_whitespace().collect::<Vec<_>>();
            Some(ReminderEntry {
                line_idx: line_idx?,
                reminder: Reminder {
                    label: reminder.label,
                    text: text.join(" ").chars().take(REMINDER_TEXT_CHARS).collect(),
                },
            })
        })
        .collect()
}

/// The display width is a maximum, so a narrower terminal wins.
fn limit_cols(term_cols: u16, max_width: Option<usize>) -> u16 {
    max_width.map_or(term_cols, |max| max.min(term_cols as usize) as u16)
}

impl ViewerState {
    fn new(opts: ViewerOptions, cols: u16, rows: u16) -> Self {
        let (file_change_tx, file_change_rx) = mpsc::channel();
        let start_in_picker = opts.picker_root.is_some();
        let has_stdin = opts.files.is_empty() && !start_in_picker;
        let file_watcher = opts
            .files
            .first()
            .and_then(|path| setup_file_watcher(path, &file_change_tx));
        let files = if has_stdin {
            vec![opts.filename.clone()]
        } else {
            opts.files
        };

        ViewerState {
            files,
            current_file_idx: (!start_in_picker).then_some(0),
            has_stdin,
            stdin_content: String::new(),
            baseline: opts.initial_content.clone(),
            baseline_shown: Vec::new(),
            changes: Vec::new(),
            change_marks: diff::Marks::default(),
            current_change: None,
            content: opts.initial_content,
            filename: opts.filename,
            theme: opts.theme,
            alternate_theme: opts.alternate_theme,
            wrapped: Vec::new(),
            doc_info: DocumentInfo::default(),
            offset: 0,
            h_offset: 0,
            cols: limit_cols(cols, opts.width_override),
            rows,
            term_cols: cols,
            syntect_res: SyntectRes::load(),
            slide_mode: opts.slide_mode,
            line_numbers: opts.line_numbers,
            labels: opts.labels,
            width_override: opts.width_override,
            center: opts.center,
            keys: opts.keys,
            search: SearchState::new(),
            toc_entries: Vec::new(),
            toc_selected: 0,
            toc_scroll: 0,
            help_scroll: 0,
            help_return_mode: ViewMode::Normal,
            link_entries: Vec::new(),
            link_selected: 0,
            link_scroll: 0,
            reminder_entries: Vec::new(),
            reminder_selected: 0,
            reminder_scroll: 0,
            fuzzy_input: String::new(),
            fuzzy_selected: 0,
            fuzzy_scroll: 0,
            file_picker: opts.picker_root.map(FilePickerState::new),
            file_picker_root_fixed: start_in_picker,
            current_slide: 0,
            slide_boundaries: Vec::new(),
            file_watcher,
            file_change_rx,
            file_change_tx,
            toast: None,
            image_cache: crate::image::ImageCache::new(),
            pending_image_urls: std::collections::VecDeque::new(),
            fast_scrolling: false,
            dirty: true,
            screen: Screen::default(),
            images_on_screen: false,
            mouse_captured: true,
            cursor_on_clickable: false,
            selection: None,
            drag_autoscroll: 0,
            autoscroll_due: Instant::now(),
            drag_col: 0,
            scrollbar_drag: None,
            list_contents: std::collections::HashMap::new(),
            nav_history: Vec::new(),
            json_view: None,
            cached_json: None,
            mode: if start_in_picker {
                ViewMode::FilePicker
            } else {
                ViewMode::Normal
            },
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), std::time::Instant::now()));
        self.dirty = true;
    }

    /// Where the frame is on the terminal. Everything but `Screen` and
    /// `handle_event` counts columns from the left edge of the frame.
    fn area(&self) -> Area {
        let margin = self.term_cols.saturating_sub(self.cols);
        Area {
            left: if self.center { margin / 2 } else { 0 },
            cols: self.cols,
            rows: self.rows,
            term_cols: self.term_cols,
        }
    }

    fn content_width(&self) -> usize {
        (self.cols as usize).saturating_sub(4)
    }

    /// Wide tables and diagrams stay wide, as the viewer scrolls them sideways.
    fn render_options(&self) -> RenderOptions {
        RenderOptions {
            line_numbers: self.line_numbers,
            overflow: Overflow::Scroll,
            labels: self.labels.clone(),
        }
    }

    fn viewport(&self) -> usize {
        (self.rows as usize).saturating_sub(2)
    }

    /// Switches view mode, cancelling any in-flight mouse selection on the way
    /// out of Normal.
    ///
    /// The selection handlers are all gated on `ViewMode::Normal`, so opening an
    /// overlay mid-drag swallows the mouse-up that would have ended the gesture.
    /// Left alone, that strands a `dragging` selection: the hover-cursor logic
    /// bails on it forever, and drag autoscroll keeps stepping the offset on a
    /// 40 ms timer until it runs out of document. Every mode transition goes
    /// through here so there is one place that can see it.
    fn set_mode(&mut self, mode: ViewMode) {
        if mode != ViewMode::Normal {
            self.selection = None;
            self.drag_autoscroll = 0;
        }
        self.scrollbar_drag = None;
        self.mode = mode;
    }

    fn link_picker_visible_entries(&self) -> usize {
        self.list_visible_entries(self.link_entries.len())
    }

    fn reminders_visible_entries(&self) -> usize {
        self.list_visible_entries(self.reminder_entries.len())
    }

    /// Keeps the selected reminder in the list and on screen, and the list free
    /// of blank rows, after a key press, reload or resize.
    fn clamp_reminders(&mut self) {
        let count = self.reminder_entries.len();
        let visible = self.reminders_visible_entries();
        self.reminder_selected = self.reminder_selected.min(count.saturating_sub(1));
        self.reminder_scroll = self
            .reminder_scroll
            .min(count.saturating_sub(visible))
            .max((self.reminder_selected + 1).saturating_sub(visible))
            .min(self.reminder_selected);
    }

    /// Rows a list overlay with `count` entries shows at once.
    fn list_visible_entries(&self, count: usize) -> usize {
        let viewport = self.viewport();
        let box_h = (count + 2).min(viewport.saturating_sub(4).max(3));
        box_h.saturating_sub(2).max(1)
    }

    fn file_picker_visible_entries(&self) -> usize {
        crate::picker_overlay::visible_capacity(self.viewport())
    }

    /// Path of the document on screen, if it is backed by a file.
    fn current_path(&self) -> Option<&str> {
        self.current_file_idx
            .filter(|&idx| !self.is_stdin(idx))
            .map(|idx| self.files[idx].as_str())
    }

    fn is_stdin(&self, idx: usize) -> bool {
        self.has_stdin && idx == 0
    }

    fn open_file_picker(&mut self) {
        // Resolve first: the parent of a bare `README.md` is an empty path.
        let current = self
            .current_path()
            .and_then(|path| listed_path(Path::new(path)).ok());

        let reusable = self.file_picker.as_ref().is_some_and(|picker| {
            self.file_picker_root_fixed
                || current
                    .as_ref()
                    .is_none_or(|path| path.starts_with(&picker.root))
        });
        if reusable && let Some(picker) = self.file_picker.as_mut() {
            picker.clear();
            picker.refresh();
        } else {
            let root = current
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            self.file_picker = Some(FilePickerState::new(root));
        }
        if let Some(current) = current
            && let Some(picker) = self.file_picker.as_mut()
        {
            picker.select_path(&current);
        }

        reset_cursor_shape(self);
        self.set_mode(ViewMode::FilePicker);
        self.dirty = true;
    }

    /// Leaves the file picker. Nobody is waiting for its scan any more.
    fn close_file_picker(&mut self) {
        if let Some(picker) = self.file_picker.as_mut() {
            picker.cancel_scan();
        }
        self.set_mode(ViewMode::Normal);
    }

    /// Opens `path`, reusing its entry in the file list if there is one, and
    /// records the previous position for Backspace. On failure nothing changes.
    fn open_path(&mut self, path: &Path) -> io::Result<()> {
        let previous = self.current_file_idx.map(|idx| (idx, self.offset));
        // Compare canonical paths to match relative and absolute spellings.
        let canonical = path.canonicalize()?;
        let existing = (0..self.files.len()).find(|&idx| {
            !self.is_stdin(idx)
                && Path::new(&self.files[idx])
                    .canonicalize()
                    .is_ok_and(|file| file == canonical)
        });
        if existing.is_none() || existing != self.current_file_idx {
            let file = match existing {
                Some(idx) => self.files[idx].clone(),
                None => openable_path(&listed_path(path)?).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8")
                })?,
            };
            let content = std::fs::read_to_string(&file)?;
            let idx = existing.unwrap_or_else(|| {
                self.files.push(file);
                self.files.len() - 1
            });
            self.show_file(idx, content);
        }
        self.nav_history.extend(previous);
        Ok(())
    }

    fn max_offset(&self) -> usize {
        if self.slide_mode {
            return 0; // slides handle their own offset
        }
        self.wrapped.len().saturating_sub(self.viewport())
    }

    fn scrollbar(&self) -> Option<Scrollbar> {
        if self.slide_mode {
            return None;
        }
        Scrollbar::new(self.wrapped.len(), self.viewport(), self.offset)
    }

    /// The scrollbar row at a terminal position, if the scrollbar is there.
    ///
    /// The blank column to its left counts too, as one cell is hard to hit.
    fn scrollbar_row_at(&self, term_row: u16, term_col: u16) -> Option<usize> {
        self.scrollbar()?;
        let row = (term_row as usize).checked_sub(1)?;
        let bar_cols = self.cols.saturating_sub(2)..self.cols;
        (row < self.viewport() && bar_cols.contains(&term_col)).then_some(row)
    }

    fn scroll_to(&mut self, offset: usize) {
        if offset != self.offset {
            self.offset = offset;
            self.dirty = true;
        }
    }

    /// Columns of `line` that don't fit the display. Only tables and diagrams
    /// have any, as other lines are wrapped.
    fn h_overflow(&self, line: &Line) -> usize {
        if !line.is_grid() {
            return 0;
        }
        line.display_width().saturating_sub(self.content_width())
    }

    /// Columns of `line` that are scrolled out of view on the left.
    fn h_shift(&self, line: &Line) -> usize {
        self.h_offset.min(self.h_overflow(line))
    }

    /// How far the lines on screen can be scrolled sideways.
    fn max_h_offset(&self) -> usize {
        let (start, end) = self.visible_line_window();
        self.wrapped
            .iter()
            .take(end)
            .skip(start)
            .take(self.viewport())
            .map(|line| self.h_overflow(line))
            .max()
            .unwrap_or(0)
    }

    fn scroll_sideways(&mut self, cols: isize) {
        // Moving the text under a held button would change what was pressed.
        if self.selection.is_some_and(|s| s.dragging) {
            return;
        }
        let max = self.max_h_offset();
        if max == 0 {
            return;
        }
        let offset = self.h_offset.min(max).saturating_add_signed(cols).min(max);
        if offset != self.h_offset {
            self.h_offset = offset;
            self.dirty = true;
        }
    }

    fn go_to_slide(&mut self, slide: usize) {
        if slide != self.current_slide {
            self.current_slide = slide;
            self.h_offset = 0;
        }
    }

    /// Scrolls to the current search match.
    fn scroll_to_match(&mut self) {
        let (viewport, max_offset) = (self.viewport(), self.max_offset());
        scroll_to_match(&self.search, &mut self.offset, viewport, max_offset);

        let Some(found) = self.search.matches.get(self.search.current_idx) else {
            return;
        };
        let Some(line) = self.wrapped.get(found.line) else {
            return;
        };
        if self.h_overflow(line) == 0 {
            return;
        }
        let (start, end) = (line.col_at_char(found.start), line.col_at_char(found.end));
        let (shift, width) = (self.h_shift(line), self.content_width());
        if start < shift || end > shift + width {
            self.h_offset = start.saturating_sub(width / 3).min(self.h_overflow(line));
        }
    }

    fn toggle_theme(&mut self) {
        std::mem::swap(&mut self.theme, &mut self.alternate_theme);
        self.rebuild();
    }

    fn is_json(&self) -> bool {
        // Without a document, `filename` is a directory that may end in anything.
        self.current_file_idx.is_some() && self.filename.ends_with(".json")
    }

    fn rebuild(&mut self) {
        // Save the scroll position before re-rendering.  finalize_layout()
        // adjusts the offset for image-row expansion, but when called from
        // rebuild() the offset was already correct for the previous layout's
        // expanded images — the delta would be double-counted.  Restoring
        // and clamping preserves the user's scroll position.
        let saved_offset = self.offset;

        let cw = self.content_width();
        let (lines, doc_info) = if self.is_json() {
            // Parse once and cache
            if self.cached_json.is_none() {
                match serde_json::from_str(&self.content) {
                    Ok(v) => self.cached_json = Some(v),
                    Err(_) => {
                        // Fall back to markdown rendering on parse error
                        self.json_view = None;
                        self.set_toast("Invalid JSON — showing as plain text");
                    }
                }
            }

            if let Some(ref value) = self.cached_json {
                if self.json_view.is_none() {
                    self.json_view = Some(crate::json::JsonViewState::new());
                }
                let jv = self.json_view.as_ref().unwrap();
                if jv.diagram_mode {
                    let cursor_path = jv.cursor_path().map(|s| s.to_string());
                    let h_off = jv.h_offset;
                    let (lines, doc_info, navigable, canvas_w) = crate::json::render_diagram(
                        value,
                        cw,
                        &self.theme,
                        &jv.expanded,
                        cursor_path.as_deref(),
                        h_off,
                    );
                    let jv = self.json_view.as_mut().unwrap();
                    jv.navigable = navigable;
                    jv.diagram_canvas_width = canvas_w;
                    jv.restore_cursor();
                    (lines, doc_info)
                } else {
                    let (lines, doc_info, navigable) =
                        crate::json::render_interactive(value, cw, &self.theme, &jv.expanded);
                    let jv = self.json_view.as_mut().unwrap();
                    jv.navigable = navigable;
                    jv.restore_cursor();
                    (lines, doc_info)
                }
            } else {
                self.json_view = None;
                crate::markdown::render_with(
                    &self.content,
                    cw,
                    &self.theme,
                    &self.render_options(),
                    &self.syntect_res,
                )
            }
        } else {
            self.json_view = None;
            crate::markdown::render_with(
                &self.content,
                cw,
                &self.theme,
                &self.render_options(),
                &self.syntect_res,
            )
        };
        // Pre-compute list content from pre-wrap lines so that word-wrapping
        // doesn't introduce artificial newlines within a single list item.
        self.list_contents.clear();
        for line in &lines {
            let list_id_opt = match line.meta {
                LineMeta::ListItem { list_id } => Some(list_id),
                LineMeta::TaskItem { list_id, .. } => Some(list_id),
                _ => None,
            };
            if let Some(list_id) = list_id_opt {
                let text: String = line.spans.iter().map(|s| s.text.as_str()).collect();
                let entry = self.list_contents.entry(list_id).or_default();
                if !entry.is_empty() {
                    entry.push('\n');
                }
                entry.push_str(&text);
            }
        }

        self.wrapped = wrap_lines_with(&lines, cw, Overflow::Scroll);
        self.doc_info = doc_info;

        // Queue any not-yet-fetched images; actual fetching happens in the
        // event loop so the first frame renders immediately.
        self.pending_image_urls.clear();
        let mut seen = std::collections::HashSet::new();
        for line in &self.wrapped {
            if let LineMeta::Image {
                ref url, row: 0, ..
            } = line.meta
                && seen.insert(url.clone())
                && !self.image_cache.has_attempted(url)
            {
                self.pending_image_urls.push_back(url.clone());
            }
        }

        // Queue pre-rendering for loaded images (non-blocking background threads)
        let bg = crate::image::color_to_rgb(self.theme.bg);
        self.image_cache.queue_all_pre_renders(cw, bg);

        self.finalize_layout();
        self.offset = saved_offset.min(self.max_offset());
        self.dirty = true;
    }

    /// Adjust image placeholder rows to match actual dimensions, then rebuild
    /// TOC, links, slide boundaries, and search indices. Called after rebuild()
    /// and whenever new image fetches complete (without re-parsing markdown).
    fn finalize_layout(&mut self) {
        let cw = self.content_width();

        // Adjust image placeholder rows to match actual image aspect ratio.
        // Track how many rows shift above the current scroll offset so we
        // can compensate and keep the viewport visually stable.
        let old_offset = self.offset;
        let mut offset_delta: isize = 0;
        let mut new_wrapped = Vec::with_capacity(self.wrapped.len());
        let mut i = 0;
        while i < self.wrapped.len() {
            if let LineMeta::Image {
                ref url,
                row: 0,
                total_rows,
                ref alt,
            } = self.wrapped[i].meta
            {
                let url = url.clone();
                let alt = alt.clone();
                // Use ideal rows if image loaded, otherwise 3 placeholder rows
                let actual_rows = if self.image_cache.has_image(&url) {
                    self.image_cache.ideal_rows(&url, cw).unwrap_or(total_rows)
                } else {
                    3
                };

                // If this image block is entirely above the viewport,
                // adjust offset to compensate for the row count change.
                if i + total_rows <= old_offset {
                    offset_delta += actual_rows as isize - total_rows as isize;
                }

                let source = self.wrapped[i].source.clone();
                for r in 0..actual_rows {
                    new_wrapped.push(Line {
                        spans: vec![],
                        meta: LineMeta::Image {
                            url: url.clone(),
                            alt: alt.clone(),
                            row: r,
                            total_rows: actual_rows,
                        },
                        source: source.clone(),
                        ..Default::default()
                    });
                }
                // Skip the original placeholder rows
                i += total_rows;
            } else {
                new_wrapped.push(self.wrapped[i].clone());
                i += 1;
            }
        }
        self.wrapped = new_wrapped;
        self.offset = (old_offset as isize + offset_delta).max(0) as usize;

        // Build TOC with pre-computed section ranges and content
        // (must be after image placeholder adjustment so line indices are final)
        self.toc_entries.clear();
        for (i, line) in self.wrapped.iter().enumerate() {
            if let LineMeta::Heading { level, ref text } = line.meta {
                self.toc_entries.push(TocEntry {
                    line_idx: i,
                    section_end: 0,
                    level,
                    text: text.clone(),
                    content: String::new(),
                });
            }
        }
        let total = self.wrapped.len();
        for i in (0..self.toc_entries.len()).rev() {
            let lvl = self.toc_entries[i].level;
            let end = self.toc_entries[i + 1..]
                .iter()
                .find(|e| e.level <= lvl)
                .map(|e| e.line_idx)
                .unwrap_or(total);
            self.toc_entries[i].section_end = end;
        }
        for i in 0..self.toc_entries.len() {
            let s = self.toc_entries[i].line_idx;
            let e = self.toc_entries[i].section_end;
            let content = self.wrapped[s..e]
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|sp| sp.text.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.toc_entries[i].content = content;
        }

        // Build link list
        self.link_entries.clear();
        let mut prev_url: Option<String> = None;
        for line in &self.wrapped {
            // Skip the indent or blockquote bar that starts a wrapped line, so
            // it doesn't split a link that continues there.
            for span in line.spans.iter().filter(|s| !s.style.decoration) {
                if let Some(ref url) = span.style.link_url {
                    let text = span.text.trim().to_string();
                    if text.is_empty() {
                        continue;
                    }
                    // Merge adjacent fragments of the same link (from line wrapping)
                    if prev_url.as_deref() == Some(url.as_str())
                        && let Some(last) = self.link_entries.last_mut()
                    {
                        last.text.push(' ');
                        last.text.push_str(&text);
                        continue;
                    }
                    self.link_entries.push(LinkEntry {
                        url: url.clone(),
                        text,
                    });
                    prev_url = Some(url.clone());
                } else {
                    prev_url = None;
                }
            }
        }

        self.reminder_entries = collect_reminders(&self.wrapped, &self.doc_info.reminders);
        self.change_marks = diff::mark(
            &self.wrapped,
            &self.changes,
            &self.content,
            &self.baseline_shown,
        );
        self.clamp_reminders();
        if self.reminder_entries.is_empty() && self.mode == ViewMode::Reminders {
            self.set_mode(ViewMode::Normal);
        }

        // Build slide boundaries
        if self.slide_mode {
            self.slide_boundaries.clear();
            self.slide_boundaries.push(0);
            for (i, line) in self.wrapped.iter().enumerate() {
                if matches!(line.meta, LineMeta::SlideBreak) {
                    self.slide_boundaries.push(i + 1);
                }
            }
        }

        // Re-search if active
        if self.search.has_results() {
            self.search.find_matches(&self.wrapped);
            self.search.jump_nearest(self.offset);
        }

        // Any relayout invalidates the selection's line indices. This is the one
        // choke point for that: it runs both from rebuild() (re-wrap, theme or
        // line-number toggle, file switch, auto-reload) and from the event loop
        // when image fetches complete and shift rows.
        self.selection = None;

        let max = self.max_offset();
        self.offset = self.offset.min(max);
    }

    /// Drain the notify channel and reload the file if it changed on disk.
    /// Returns true if the content was reloaded or the watcher was re-established.
    fn poll_file_changes(&mut self) -> bool {
        let mut changed = false;
        let mut need_rewatch = false;
        while let Ok(event) = self.file_change_rx.try_recv() {
            if let Ok(event) = event {
                if event.kind.is_modify() || event.kind.is_create() {
                    changed = true;
                } else if event.kind.is_remove() {
                    // Atomic saves (write tmp + rename) produce remove/rename
                    // events that kill the inotify watch on the old inode.
                    need_rewatch = true;
                    changed = true;
                } else if matches!(event.kind, notify::EventKind::Any) {
                    changed = true;
                }
            }
        }
        if !changed {
            return false;
        }
        let Some(path) = self.current_path() else {
            return false;
        };
        let mut reloaded = false;
        if let Ok(new_content) = std::fs::read_to_string(path)
            && new_content != self.content
        {
            self.reload(new_content);
            reloaded = true;
        }
        // Re-establish the watch after atomic saves (inode was replaced).
        // Done regardless of reload success so future changes are still detected.
        if need_rewatch {
            self.watch_current_file();
        }
        reloaded || need_rewatch
    }

    /// Shows the new content of the current file and marks what changed.
    fn reload(&mut self, content: String) {
        if self.changes.is_empty() {
            // The lines on screen are still those of the baseline
            self.baseline_shown = diff::shown_lines(&self.wrapped);
        }
        self.content = content;
        self.cached_json = None;
        self.update_changes();
        self.rebuild();
        self.set_toast(match self.change_marks.starts.len() {
            // There is no line left to put a mark on
            0 if !self.changes.is_empty()
                && self.baseline_shown.contains(&true)
                && diff::shown_lines(&self.wrapped).is_empty() =>
            {
                "File reloaded · no text is left".to_string()
            }
            0 => "File reloaded".to_string(),
            1 => "File reloaded · 1 change".to_string(),
            n => format!("File reloaded · {n} changes"),
        });
    }

    /// Set up the file watcher for the current file.
    fn watch_current_file(&mut self) {
        self.file_watcher = self
            .current_path()
            .and_then(|path| setup_file_watcher(path, &self.file_change_tx));
        // Drain any stale events from the previous watch
        while self.file_change_rx.try_recv().is_ok() {}
    }

    fn switch_file(&mut self, idx: usize) -> bool {
        if idx >= self.files.len() {
            return false;
        }
        if self.current_file_idx == Some(idx) {
            return true;
        }
        let content = if self.is_stdin(idx) {
            std::mem::take(&mut self.stdin_content)
        } else if let Ok(content) = std::fs::read_to_string(&self.files[idx]) {
            content
        } else {
            return false;
        };
        self.show_file(idx, content);
        true
    }

    /// Makes `files[idx]` the document on screen.
    fn show_file(&mut self, idx: usize, content: String) {
        // Cancel in-flight image fetches from the previous file so their
        // completions don't trigger spurious rebuilds on the new file.
        self.image_cache.cancel_in_flight();
        let previous = std::mem::replace(&mut self.content, content);
        if self.current_file_idx.is_some_and(|idx| self.is_stdin(idx)) {
            // Stdin cannot be read again, so keep it for the way back.
            self.stdin_content = previous;
        }
        self.current_file_idx = Some(idx);
        self.filename = self.files[idx].clone();
        self.reset_baseline();
        self.offset = 0;
        self.h_offset = 0;
        self.search.clear();
        self.json_view = None;
        self.cached_json = None;
        self.current_slide = 0;
        self.rebuild();
        self.watch_current_file();
    }

    /// Finds the changes since the file was opened. The marks follow with the
    /// next `rebuild()`.
    fn update_changes(&mut self) {
        // Not with the previous content, so that the changes of several saves
        // add up
        self.changes = if self.is_json() {
            // Its lines have no source, so nothing could be marked
            Vec::new()
        } else {
            diff::changes(&self.baseline, &self.content, &self.baseline_shown)
        };
        self.current_change = None;
    }

    /// Forgets the changes so far.
    fn reset_baseline(&mut self) {
        self.baseline.clone_from(&self.content);
        self.changes.clear();
        self.change_marks = diff::Marks::default();
        self.current_change = None;
    }

    /// Scrolls to the next or previous change, going around at the ends.
    fn jump_to_change(&mut self, forward: bool) {
        let starts = &self.change_marks.starts;
        let count = starts.len();
        if count == 0 {
            self.set_toast("No changes are marked");
            return;
        }
        if self.slide_mode {
            self.jump_to_changed_slide(forward);
            return;
        }
        // Go on from the last one, unless it was scrolled out of view
        let screen = self.offset..self.offset + self.viewport();
        let current = self
            .current_change
            .filter(|&i| starts.get(i).is_some_and(|line| screen.contains(line)));
        let below = starts.partition_point(|&line| line < screen.start);
        let target = match (current, forward) {
            (Some(i), true) => i + 1,
            (Some(i), false) => i + count - 1,
            (None, true) => below,
            (None, false) => below + count - 1,
        } % count;
        let line = starts[target];
        self.current_change = Some(target);
        // Leave some lines above it for context
        let offset = line.saturating_sub(self.viewport() / 4);
        self.scroll_to(offset.min(self.max_offset()));
        self.set_toast(format!("Change {}/{count}", target + 1));
    }

    /// Goes to the next or previous slide with a change, going around at the
    /// ends. Slides don't scroll, so there is nothing to jump to within one.
    fn jump_to_changed_slide(&mut self, forward: bool) {
        let boundaries = &self.slide_boundaries;
        let mut slides: Vec<usize> = self
            .change_marks
            .starts
            .iter()
            .map(|&line| {
                boundaries
                    .partition_point(|&start| start <= line)
                    .saturating_sub(1)
            })
            .collect();
        slides.dedup();
        let count = slides.len();
        if count == 0 {
            return;
        }
        let target = if forward {
            slides.partition_point(|&slide| slide <= self.current_slide)
        } else {
            slides.partition_point(|&slide| slide < self.current_slide) + count - 1
        } % count;
        self.go_to_slide(slides[target]);
        self.set_toast(format!("Changed slide {}/{count}", target + 1));
    }

    /// Repeats a checkbox toggle at `offset` of the content in the baseline, as
    /// the user knows about this change and it needs no mark.
    fn toggle_in_baseline(&mut self, offset: usize, original: &str, replacement: &str) {
        let line_start = self.content[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line = self.content[..line_start].matches('\n').count();
        let Some(old_line) = diff::old_line(&self.changes, line) else {
            // Part of a change, which the toggle may have undone
            self.update_changes();
            return;
        };
        let old_start: usize = self
            .baseline
            .split_inclusive('\n')
            .take(old_line)
            .map(str::len)
            .sum();
        let at = old_start + offset - line_start;
        if self.baseline.get(at..at + 3) == Some(original) {
            self.baseline.replace_range(at..at + 3, replacement);
        }
    }

    /// Clears the marks. Later changes are compared with the file as it is now.
    fn clear_changes(&mut self) {
        let had_marks = !self.change_marks.starts.is_empty();
        self.reset_baseline();
        self.set_toast(if had_marks {
            "Change marks cleared"
        } else {
            "No changes are marked"
        });
    }

    fn heading_lines(&self) -> Vec<usize> {
        self.toc_entries.iter().map(|e| e.line_idx).collect()
    }

    fn find_code_block_at_offset(&self) -> Option<usize> {
        let line_idx = self.offset + self.viewport() / 2;
        // Search around the center of the viewport
        for delta in 0..self.viewport() {
            for &idx in &[line_idx.wrapping_sub(delta), line_idx + delta] {
                if let Some(line) = self.wrapped.get(idx)
                    && let LineMeta::CodeContent { block_id, .. } = line.meta
                {
                    return Some(block_id);
                }
            }
        }
        None
    }

    /// Returns the TOC entry that owns the given wrapped-line index.
    fn toc_entry_for_line(&self, line_idx: usize) -> Option<&TocEntry> {
        self.toc_entries
            .iter()
            .rev()
            .find(|e| e.line_idx <= line_idx && line_idx < e.section_end)
    }

    /// Returns the pre-computed plain text of the list with the given id.
    fn list_text(&self, target_id: usize) -> String {
        self.list_contents
            .get(&target_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Toggle a task list checkbox using the byte offset of `[` recorded
    /// by pulldown-cmark during rendering.  This avoids re-parsing the
    /// source and guarantees the toggled position matches the parser's view.
    fn toggle_task(&mut self, bracket_offset: usize, currently_checked: bool) {
        let content = self.content.as_bytes();

        // Validate that the offset still points at a [?] checkbox pattern.
        if bracket_offset + 2 >= content.len()
            || content[bracket_offset] != b'['
            || content[bracket_offset + 2] != b']'
        {
            return;
        }

        let check_byte = content[bracket_offset + 1];
        let (replacement, original) = match check_byte {
            b'x' => ("[ ]", "[x]"),
            b'X' => ("[ ]", "[X]"),
            b' ' => ("[x]", "[ ]"),
            _ => return,
        };

        self.content
            .replace_range(bracket_offset..bracket_offset + 3, replacement);

        // Write back to file if sourced from a file.
        if let Some(path) = self.current_path()
            && Path::new(path).exists()
            && std::fs::write(path, &self.content).is_err()
        {
            self.content
                .replace_range(bracket_offset..bracket_offset + 3, original);
            self.set_toast("Write failed");
            return;
        }

        self.toggle_in_baseline(bracket_offset, original, replacement);
        self.rebuild();
        let label = if currently_checked {
            "Unchecked"
        } else {
            "Checked"
        };
        self.set_toast(label);
    }

    /// The range of wrapped-line indices visible in the viewport: `(start, end)`.
    ///
    /// In slide mode the window is bounded by the current slide's boundaries so
    /// content from the next slide never bleeds in; otherwise it starts at the
    /// scroll offset and is unbounded above. Every row-to-line mapping must go
    /// through here — this used to be recomputed independently in three places,
    /// and the copy-on-click path was missing the slide-mode branch.
    fn visible_line_window(&self) -> (usize, usize) {
        if self.slide_mode {
            let start = self
                .slide_boundaries
                .get(self.current_slide)
                .copied()
                .unwrap_or(0);
            let end = self
                .slide_boundaries
                .get(self.current_slide + 1)
                .copied()
                .unwrap_or(self.wrapped.len());
            (start, end)
        } else {
            (self.offset, usize::MAX)
        }
    }

    /// Returns the wrapped-line index for a given terminal row, if it maps to content.
    fn line_idx_at_row(&self, term_row: usize) -> Option<usize> {
        // `render_frame` draws content at rows 1..=viewport(); row 0 is the title
        // bar and row viewport()+1 is the status bar. Without the upper bound the
        // status-bar row resolves to the line just past the last visible one.
        if term_row < 1 || term_row > self.viewport() {
            return None;
        }
        let (start, end) = self.visible_line_window();
        let idx = start + (term_row - 1);
        if idx < self.wrapped.len() && idx < end {
            Some(idx)
        } else {
            None
        }
    }

    /// Resolves a terminal (row, col) to a document-relative selection position.
    ///
    /// Returns `None` for rows outside the content area (title bar, status bar,
    /// past the last line), so clicking chrome does not start a selection.
    fn selection_pos_at(&self, term_row: usize, term_col: usize) -> Option<(usize, usize)> {
        let line_idx = self.line_idx_at_row(term_row)?;
        let line = self.wrapped.get(line_idx)?;
        Some((line_idx, self.char_offset_at(line, term_col)))
    }

    /// The character offset on `line` at a terminal column.
    fn char_offset_at(&self, line: &Line, term_col: usize) -> usize {
        let mut col = term_col.saturating_sub(Self::GUTTER_COLS);
        if self.h_overflow(line) > 0 {
            // Past the right edge there is more text, which is out of view.
            col = col.min(self.content_width()) + self.h_shift(line);
        }
        line.char_offset_at_col(col)
    }

    /// Like `selection_pos_at`, but clamps out-of-range rows to the nearest
    /// selectable line instead of returning `None`.
    ///
    /// Used while dragging so sweeping into the title bar or past the last line
    /// extends the selection to that edge rather than freezing it.
    fn selection_pos_clamped(&self, term_row: usize, term_col: usize) -> Option<(usize, usize)> {
        let (start, end) = self.visible_line_window();
        let last = self.wrapped.len().min(end).checked_sub(1)?;
        let row = term_row.clamp(1, self.viewport().max(1));
        let idx = (start + row - 1).min(last);
        let line = self.wrapped.get(idx)?;
        Some((idx, self.char_offset_at(line, term_col)))
    }

    /// True when every span on `line` is decoration — a code block's top or
    /// bottom border, which should contribute nothing rather than a blank line.
    ///
    /// Guards on a non-empty span list so genuinely blank document lines still
    /// produce a newline.
    fn is_all_decoration(line: &Line) -> bool {
        !line.spans.is_empty() && line.spans.iter().all(|s| s.style.decoration)
    }

    /// True when `line` can contribute text to a copied selection.
    ///
    /// Image rows carry no text and pure-frame rows are scaffolding, so
    /// `selection_text` skips both. The highlight has to agree: painting a row
    /// as selected advertises content that a paste will not contain. This is the
    /// single predicate all three sites share.
    fn contributes_to_copy(line: &Line) -> bool {
        !matches!(line.meta, LineMeta::Image { .. }) && !Self::is_all_decoration(line)
    }

    /// Extracts `[start, end)` (in character offsets) from one line, skipping
    /// decoration spans.
    ///
    /// Offsets are measured against the *full* span list including decoration, so
    /// they stay aligned with what `char_offset_at_col` produced from the mouse
    /// column; decoration characters are filtered during the copy rather than
    /// before it, which would shift every offset.
    fn line_copy_text(line: &Line, start: usize, end: usize) -> String {
        let mut out = String::new();
        let mut off = 0;
        for span in &line.spans {
            let len = span.text.chars().count();
            if !span.style.decoration {
                for (j, ch) in span.text.chars().enumerate() {
                    let abs = off + j;
                    if abs >= start && abs < end {
                        out.push(ch);
                    }
                }
            }
            off += len;
        }
        out
    }

    /// The currently selected text, exactly as it would be copied.
    ///
    /// The end position is exclusive, which makes a press-and-release on one
    /// character an empty selection — that is what distinguishes a click from a
    /// drag. Lines that were only wrapped to fit are rejoined, so wrapped code
    /// pastes as it was written. Image rows contribute nothing.
    fn selection_text(&self) -> String {
        let Some(sel) = self.selection else {
            return String::new();
        };
        let ((start_line, start_col), (end_line, end_col)) = sel.ordered();
        let mut out = String::new();
        let mut copied_any = false;
        // Whether a real line break separates this row from the last copied one.
        // Tracked across skipped rows, which may be where the new line began.
        let mut line_break = false;
        for idx in start_line..=end_line {
            let Some(line) = self.wrapped.get(idx) else {
                break;
            };
            line_break |= line.soft_wrap.is_none();
            if !Self::contributes_to_copy(line) {
                continue;
            }
            let len = line.char_len();
            let from = if idx == start_line {
                start_col.min(len)
            } else {
                0
            };
            let to = if idx == end_line {
                end_col.min(len)
            } else {
                len
            };
            if copied_any {
                if line_break {
                    out.push('\n');
                } else if let Some(gap) = &line.soft_wrap {
                    out.push_str(gap);
                }
            }
            out.push_str(&Self::line_copy_text(line, from, to));
            copied_any = true;
            line_break = false;
        }
        out
    }

    /// Advances drag autoscroll by one line and extends the selection to the new
    /// edge position. Returns true if anything moved.
    ///
    /// Driven by the event loop on a timer rather than by mouse events: a pointer
    /// held still at the viewport edge emits nothing, but the selection should
    /// keep growing.
    fn step_drag_autoscroll(&mut self) -> bool {
        if self.drag_autoscroll == 0 {
            return false;
        }
        if self.slide_mode
            || self.mode != ViewMode::Normal
            || self.selection.is_none_or(|s| !s.dragging)
        {
            // The drag ended without an Up we could act on: `m` dropped mouse
            // capture mid-drag (so no further mouse events arrive at all), a
            // relayout cleared the selection, an overlay opened (mouse events
            // only reach the selection handlers in Normal mode, so the release
            // is swallowed), or slide mode took over. Disarm here too, not just
            // at the document edge — while this is non-zero the event loop pins
            // its poll timeout to the autoscroll cadence, and nothing else would
            // ever reset it.
            self.drag_autoscroll = 0;
            return false;
        }
        self.autoscroll_due = Instant::now() + AUTOSCROLL_INTERVAL;
        let scrolled_up = self.drag_autoscroll < 0;
        let prev = self.offset;
        if scrolled_up {
            self.offset = self.offset.saturating_sub(1);
        } else {
            self.offset = (self.offset + 1).min(self.max_offset());
        }
        if self.offset == prev {
            // Already at the document edge. Disarm, or a mouse-up we never
            // received (button released outside the terminal, or a dropped
            // event) would pin the event loop at the autoscroll cadence
            // forever. A further Drag at the edge re-arms it.
            self.drag_autoscroll = 0;
            return false;
        }
        let row = if scrolled_up { 1 } else { self.viewport() };
        if let Some(pos) = self.selection_pos_clamped(row, self.drag_col as usize)
            && let Some(sel) = self.selection.as_mut()
        {
            sel.cursor = pos;
            // The document moved under the pointer, so the release must copy
            // rather than run the click action on the pressed line.
            sel.moved = true;
        }
        true
    }

    /// The selected character range within `line_idx`, for highlighting.
    ///
    /// Returns `None` when the line falls outside the selection, or when it
    /// contributes nothing to the copy.
    fn selection_range_for_line(&self, line_idx: usize) -> Option<(usize, usize)> {
        let sel = self.selection?;
        let ((start_line, start_col), (end_line, end_col)) = sel.ordered();
        if line_idx < start_line || line_idx > end_line {
            return None;
        }
        let line = self.wrapped.get(line_idx)?;
        if !Self::contributes_to_copy(line) {
            return None;
        }
        let from = if line_idx == start_line { start_col } else { 0 };
        let to = if line_idx == end_line {
            end_col
        } else {
            line.char_len()
        };
        if from >= to { None } else { Some((from, to)) }
    }

    /// True if the selection covers `line_idx` through to end-of-line, meaning
    /// the highlight should extend across the trailing fill so multi-line
    /// selections read as one contiguous block instead of a ragged right edge.
    fn selection_fills_line(&self, line_idx: usize) -> bool {
        // A row that contributes nothing to the copy must not be filled either:
        // that would advertise content a paste will not contain. Nor must a row
        // closed by frame, where the fill would start outside the box.
        if !self.wrapped.get(line_idx).is_some_and(|l| {
            Self::contributes_to_copy(l) && l.spans.last().is_none_or(|s| !s.style.decoration)
        }) {
            return false;
        }
        self.selection.is_some_and(|sel| {
            let ((start_line, _), (end_line, _)) = sel.ordered();
            line_idx >= start_line && line_idx < end_line
        })
    }

    /// Returns true if the line at `line_idx` has copyable metadata.
    fn is_copyable_line(&self, line_idx: usize) -> bool {
        self.wrapped.get(line_idx).is_some_and(|l| {
            matches!(
                l.meta,
                LineMeta::CodeContent { .. }
                    | LineMeta::Heading { .. }
                    | LineMeta::ListItem { .. }
                    | LineMeta::TaskItem { .. }
            )
        })
    }

    /// Width of the left gutter ("│ ") in terminal columns.
    const GUTTER_COLS: usize = 2;

    /// Returns the link URL at the given terminal (row, col), if any.
    fn link_at_position(&self, term_row: usize, term_col: usize) -> Option<&str> {
        // Row 0 is the title bar; content starts at row 1.
        let line_idx = self.line_idx_at_row(term_row)?;
        self.link_at_line_col(line_idx, term_col)
    }

    /// Returns the link URL at `term_col` on an already-resolved wrapped line.
    ///
    /// Split out from `link_at_position` so a click deferred to mouse-up can be
    /// dispatched against the line it was *pressed* on rather than whatever now
    /// sits under the release row — the two differ if the view scrolled while
    /// the button was held.
    fn link_at_line_col(&self, line_idx: usize, term_col: usize) -> Option<&str> {
        let content_col = term_col.checked_sub(Self::GUTTER_COLS)?;
        if content_col >= self.content_width() {
            return None;
        }
        let line = self.wrapped.get(line_idx)?;
        let content_col = content_col + self.h_shift(line);
        let mut col = 0;
        for span in &line.spans {
            let span_len = UnicodeWidthStr::width(span.text.as_str());
            if content_col >= col && content_col < col + span_len {
                return span.style.link_url.as_deref();
            }
            col += span_len;
        }
        None
    }

    fn lines_to_text(&self, start: usize, end: usize) -> String {
        let s = start.min(self.wrapped.len());
        let e = end.min(self.wrapped.len());
        self.wrapped[s..e]
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn full_text(&self) -> String {
        self.lines_to_text(0, self.wrapped.len())
    }
}

// ── Event handling ──────────────────────────────────────────────────────────

fn open_help(state: &mut ViewerState) {
    reset_cursor_shape(state);
    state.help_scroll = 0;
    state.help_return_mode = state.mode;
    state.set_mode(ViewMode::Help);
    state.dirty = true;
}

fn close_help(state: &mut ViewerState) {
    state.set_mode(state.help_return_mode);
    state.dirty = true;
}

/// Total and visible rows of the help overlay.
fn help_scroll_extent(state: &ViewerState) -> (usize, usize) {
    let sections = help_sections(&state.keys);
    let (_, _, _, _, visible) =
        help_box_dimensions(&sections, state.cols as usize, state.viewport());
    (help_total_rows(&sections), visible)
}

fn handle_event(state: &mut ViewerState, mut ev: Event) -> bool {
    // Nothing in the margins can be clicked, but a drag may go on there.
    let mut on_frame = true;
    if let Event::Mouse(me) = &mut ev {
        let area = state.area();
        on_frame = area.contains_col(me.column);
        me.column = me.column.saturating_sub(area.left);
    }
    match ev {
        Event::Key(mut ke) if ke.kind == KeyEventKind::Press => {
            if ke.code == KeyCode::Char('c') && ke.modifiers.contains(KeyModifiers::CONTROL) {
                return true;
            }
            // From here on, keys are the built-in ones
            let context = key_context(state);
            let Some((code, modifiers)) = state.keys.translate(context, ke.code, ke.modifiers)
            else {
                return false;
            };
            ke.code = code;
            ke.modifiers = modifiers;

            // Repaint from scratch, in case another program wrote to the terminal
            if ke.code == KeyCode::Char('l') && ke.modifiers.contains(KeyModifiers::CONTROL) {
                state.screen.invalidate();
                state.dirty = true;
                return false;
            }
            if is_help_toggle(
                ke.code,
                ke.modifiers,
                state.mode,
                state.slide_mode,
                json_nav_active(state),
            ) {
                if state.mode == ViewMode::Help {
                    close_help(state);
                } else {
                    open_help(state);
                }
                return false;
            }
            if state.mode == ViewMode::Help {
                let (total, visible) = help_scroll_extent(state);
                let prev_scroll = state.help_scroll;
                let prev_mode = state.mode;
                match ke.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        close_help(state);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if state.help_scroll + visible < total {
                            state.help_scroll += 1;
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        state.help_scroll = state.help_scroll.saturating_sub(1);
                    }
                    KeyCode::PageDown | KeyCode::Char(' ') => {
                        state.help_scroll =
                            (state.help_scroll + visible).min(total.saturating_sub(visible));
                    }
                    KeyCode::PageUp | KeyCode::Char('b') => {
                        state.help_scroll = state.help_scroll.saturating_sub(visible);
                    }
                    KeyCode::Home | KeyCode::Char('g') => {
                        state.help_scroll = 0;
                    }
                    KeyCode::End | KeyCode::Char('G') => {
                        state.help_scroll = total.saturating_sub(visible);
                    }
                    _ => {}
                }
                if state.help_scroll != prev_scroll || state.mode != prev_mode {
                    state.dirty = true;
                }
                return false;
            }
            match state.mode {
                ViewMode::Normal => {
                    state.dirty = true;
                    return handle_normal(state, ke.code, ke.modifiers);
                }
                ViewMode::Search => {
                    state.dirty = true;
                    handle_search(state, ke.code);
                }
                ViewMode::Toc => {
                    let prev = (state.toc_selected, state.toc_scroll, state.mode);
                    handle_toc(state, ke.code);
                    if (state.toc_selected, state.toc_scroll, state.mode) != prev {
                        state.dirty = true;
                    }
                }
                ViewMode::LinkPicker => {
                    let prev = (state.link_selected, state.link_scroll, state.mode);
                    handle_link_picker(state, ke.code);
                    if (state.link_selected, state.link_scroll, state.mode) != prev {
                        state.dirty = true;
                    }
                }
                ViewMode::Reminders => {
                    let prev = (state.reminder_selected, state.reminder_scroll, state.mode);
                    let prev_offset = state.offset;
                    handle_reminders(state, ke.code);
                    if (state.reminder_selected, state.reminder_scroll, state.mode) != prev
                        || state.offset != prev_offset
                    {
                        state.dirty = true;
                    }
                }
                ViewMode::FuzzyHeading => {
                    let prev = (
                        state.fuzzy_selected,
                        state.fuzzy_scroll,
                        state.fuzzy_input.clone(),
                        state.mode,
                    );
                    handle_fuzzy(state, ke.code, ke.modifiers);
                    if (
                        state.fuzzy_selected,
                        state.fuzzy_scroll,
                        state.fuzzy_input.clone(),
                        state.mode,
                    ) != prev
                    {
                        state.dirty = true;
                    }
                }
                ViewMode::FilePicker => {
                    state.dirty = true;
                    return handle_file_picker(state, ke.code, ke.modifiers);
                }
                ViewMode::Help => {}
            }
        }
        Event::Mouse(me) if handle_scrollbar_mouse(state, me) => {}
        Event::Mouse(me) => match me.kind {
            MouseEventKind::ScrollDown => {
                let prev_offset = state.offset;
                let prev_slide = state.current_slide;
                let prev_help = state.help_scroll;
                let prev_toc = (state.toc_selected, state.toc_scroll);
                let prev_reminders = (state.reminder_selected, state.reminder_scroll);
                let prev_fuzzy = (state.fuzzy_selected, state.fuzzy_scroll);
                let prev_picker = state.file_picker.as_ref().map(|p| (p.selected, p.scroll));
                match state.mode {
                    ViewMode::Help => {
                        let (total, visible) = help_scroll_extent(state);
                        if state.help_scroll + visible < total {
                            state.help_scroll =
                                (state.help_scroll + 3).min(total.saturating_sub(visible));
                        }
                    }
                    ViewMode::Toc => {
                        handle_toc(state, KeyCode::Down);
                    }
                    ViewMode::Reminders => {
                        handle_reminders(state, KeyCode::Down);
                    }
                    ViewMode::FuzzyHeading => {
                        handle_fuzzy(state, KeyCode::Down, KeyModifiers::empty());
                    }
                    ViewMode::FilePicker => {
                        handle_file_picker(state, KeyCode::Down, KeyModifiers::empty());
                    }
                    _ if state.slide_mode => {
                        if state.current_slide + 1 < state.slide_boundaries.len() {
                            state.go_to_slide(state.current_slide + 1);
                        }
                    }
                    _ => {
                        let max = state.max_offset();
                        state.offset = (state.offset + 3).min(max);
                    }
                }
                if state.offset != prev_offset
                    || state.current_slide != prev_slide
                    || state.help_scroll != prev_help
                    || (state.toc_selected, state.toc_scroll) != prev_toc
                    || (state.reminder_selected, state.reminder_scroll) != prev_reminders
                    || (state.fuzzy_selected, state.fuzzy_scroll) != prev_fuzzy
                    || state.file_picker.as_ref().map(|p| (p.selected, p.scroll)) != prev_picker
                {
                    state.dirty = true;
                }
            }
            MouseEventKind::ScrollUp => {
                let prev_offset = state.offset;
                let prev_slide = state.current_slide;
                let prev_help = state.help_scroll;
                let prev_toc = (state.toc_selected, state.toc_scroll);
                let prev_reminders = (state.reminder_selected, state.reminder_scroll);
                let prev_fuzzy = (state.fuzzy_selected, state.fuzzy_scroll);
                let prev_picker = state.file_picker.as_ref().map(|p| (p.selected, p.scroll));
                match state.mode {
                    ViewMode::Help => {
                        state.help_scroll = state.help_scroll.saturating_sub(3);
                    }
                    ViewMode::Toc => {
                        handle_toc(state, KeyCode::Up);
                    }
                    ViewMode::Reminders => {
                        handle_reminders(state, KeyCode::Up);
                    }
                    ViewMode::FuzzyHeading => {
                        handle_fuzzy(state, KeyCode::Up, KeyModifiers::empty());
                    }
                    ViewMode::FilePicker => {
                        handle_file_picker(state, KeyCode::Up, KeyModifiers::empty());
                    }
                    _ if state.slide_mode => {
                        state.go_to_slide(state.current_slide.saturating_sub(1));
                    }
                    _ => {
                        state.offset = state.offset.saturating_sub(3);
                    }
                }
                if state.offset != prev_offset
                    || state.current_slide != prev_slide
                    || state.help_scroll != prev_help
                    || (state.toc_selected, state.toc_scroll) != prev_toc
                    || (state.reminder_selected, state.reminder_scroll) != prev_reminders
                    || (state.fuzzy_selected, state.fuzzy_scroll) != prev_fuzzy
                    || state.file_picker.as_ref().map(|p| (p.selected, p.scroll)) != prev_picker
                {
                    state.dirty = true;
                }
            }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight
                if matches!(state.mode, ViewMode::Normal | ViewMode::Search) =>
            {
                state.scroll_sideways(if me.kind == MouseEventKind::ScrollLeft {
                    -H_WHEEL_STEP
                } else {
                    H_WHEEL_STEP
                });
            }
            // Mouse-down starts a selection; it deliberately does *not* run the
            // click action. That happens on release, once we know whether the
            // gesture was a click or a drag — which matters because one of the
            // click actions (task toggle) writes to the file on disk.
            MouseEventKind::Down(MouseButton::Left) if state.mode == ViewMode::Normal => {
                state.dirty = true;
                state.drag_autoscroll = 0;
                state.selection = state
                    .selection_pos_at(me.row as usize, me.column as usize)
                    .filter(|_| on_frame)
                    .map(|pos| Selection::new(pos, me.column));
            }
            MouseEventKind::Drag(MouseButton::Left) if state.mode == ViewMode::Normal => {
                let row = me.row as usize;
                let viewport = state.viewport();
                state.drag_col = me.column;

                if let Some(pos) = state.selection_pos_clamped(row, me.column as usize)
                    && let Some(sel) = state.selection.as_mut()
                    && sel.dragging
                {
                    if !sel.moved && sel.exceeds_drag_threshold(pos.0, me.column) {
                        sel.moved = true;
                    }
                    // Below the threshold the cursor stays pinned to the anchor,
                    // so a jittery click neither paints a stray one-cell
                    // highlight nor stops being a click. Past it, only repaint
                    // when the resolved position actually changes: `?1003h`
                    // reports every cell of motion.
                    if sel.moved && sel.cursor != pos {
                        sel.cursor = pos;
                        state.dirty = true;
                    }
                }

                // Arm autoscroll while the pointer is above or below the content
                // area. The event loop advances it on a timer, because a
                // stationary pointer produces no further motion events. The first
                // and last content rows must not arm it: they hold text that can
                // be selected, and scrolling would pull it out from under the
                // pointer. The title and status bars are always there to drag to.
                let direction = if !state.selection.is_some_and(|s| s.dragging) {
                    0
                } else if row < 1 {
                    -1
                } else if row > viewport {
                    1
                } else {
                    0
                };
                if direction != 0 && state.drag_autoscroll == 0 {
                    state.autoscroll_due = Instant::now() + AUTOSCROLL_INTERVAL;
                }
                state.drag_autoscroll = direction;
            }
            MouseEventKind::Up(MouseButton::Left) if state.mode == ViewMode::Normal => {
                state.drag_autoscroll = 0;
                let sel = state.selection.as_mut().filter(|s| s.dragging);
                let Some(sel) = sel else { return false };
                sel.dragging = false;
                // Copy out before the borrow ends; the click path below needs the
                // press position, not the release event's.
                let (moved, anchor_line, anchor_col) = (sel.moved, sel.anchor.0, sel.anchor_col);
                if moved {
                    // A real drag: copy the selected text and leave the
                    // highlight standing as confirmation of what was copied.
                    let text = state.selection_text();
                    if text.is_empty() {
                        // Swept across image rows or code-block borders only, or
                        // wandered back to the anchor — drop the highlight rather
                        // than leave it implying a copy. Deliberately does *not*
                        // fall through to the click action: the gesture was a
                        // drag, and one click action writes the file to disk.
                        state.selection = None;
                        state.set_toast("Nothing to copy");
                        return false;
                    }
                    let lines = text.lines().count();
                    match copy_to_clipboard(&text) {
                        Ok(()) => state.set_toast(if lines > 1 {
                            format!("Copied {lines} lines")
                        } else {
                            "Copied selection".to_string()
                        }),
                        Err(e) => state.set_toast(format!("Copy failed: {e}")),
                    }
                    return false;
                }
                // The pointer never left the anchor cell: this was a click. Drop
                // the selection and dispatch the action mouse-down deferred.
                //
                // Dispatched against the anchor, not the release event. A scroll
                // between press and release (wheel, or a `j`/`k` keypress) moves
                // the document under a stationary pointer, so the release row
                // resolves to a different line than the one clicked — and one of
                // these actions toggles a checkbox and writes the file.
                state.selection = None;
                state.dirty = true;
                if let Some(url) = state
                    .link_at_line_col(anchor_line, anchor_col as usize)
                    .map(String::from)
                {
                    dispatch_link(state, &url);
                } else if let Some(line) = state.wrapped.get(anchor_line) {
                    match line.meta {
                        LineMeta::CodeContent { block_id, .. } => {
                            if let Some(block) = state.doc_info.code_blocks.get(block_id)
                                && copy_to_clipboard(&block.content).is_ok()
                            {
                                state.set_toast("Code block copied");
                            }
                        }
                        LineMeta::Heading { .. } => {
                            if let Some(entry) = state.toc_entry_for_line(anchor_line) {
                                let text = entry.content.clone();
                                let label = if entry.text.chars().count() > 30 {
                                    let truncated: String = entry.text.chars().take(27).collect();
                                    format!("{}...", truncated)
                                } else {
                                    entry.text.clone()
                                };
                                if copy_to_clipboard(&text).is_ok() {
                                    state.set_toast(format!("Copied: {}", label));
                                }
                            }
                        }
                        LineMeta::ListItem { list_id } => {
                            let text = state.list_text(list_id);
                            if copy_to_clipboard(&text).is_ok() {
                                state.set_toast("List copied");
                            }
                        }
                        LineMeta::TaskItem {
                            checked,
                            bracket_offset,
                            ..
                        } => {
                            state.toggle_task(bracket_offset, checked);
                        }
                        _ => {}
                    }
                }
            }
            MouseEventKind::Moved if state.mode == ViewMode::Normal => {
                // Some terminals emit Moved alongside Drag; don't let the
                // hand-cursor logic fight an in-progress selection.
                if state.selection.is_some_and(|s| s.dragging) || state.scrollbar_drag.is_some() {
                    return false;
                }
                let on_link = state
                    .link_at_position(me.row as usize, me.column as usize)
                    .is_some();
                let on_copyable = !on_link
                    && state
                        .line_idx_at_row(me.row as usize)
                        .is_some_and(|idx| state.is_copyable_line(idx));
                let on_scrollbar = state.scrollbar_row_at(me.row, me.column).is_some();
                let on_clickable = on_frame && (on_link || on_copyable || on_scrollbar);
                if on_clickable != state.cursor_on_clickable {
                    state.cursor_on_clickable = on_clickable;
                    let mut stdout = io::stdout();
                    if on_clickable {
                        // OSC 22: set mouse pointer to "pointer" (hand cursor)
                        let _ = queue!(stdout, Print("\x1b]22;pointer\x07"));
                    } else {
                        let _ = queue!(stdout, Print("\x1b]22;default\x07"));
                    }
                    let _ = stdout.flush();
                }
            }
            _ => {}
        },
        Event::Resize(c, r) => {
            state.cols = limit_cols(c, state.width_override);
            state.term_cols = c;
            state.rows = r;
            // The terminal may have moved or cut its contents, even if several
            // resizes in a row end at the size of the last frame.
            state.screen.invalidate();
            state.image_cache.update_cell_aspect();
            state.rebuild();
        }
        _ => {}
    }
    false
}

/// Scrolls with the scrollbar. Returns true if the event was consumed.
///
/// Pressing the thumb holds it where it was grabbed. Pressing the track centers
/// the thumb on the pointer, and the same press can go on as a drag.
fn handle_scrollbar_mouse(state: &mut ViewerState, me: MouseEvent) -> bool {
    match me.kind {
        // Overlays cover the document, so only the modes without one scroll it.
        MouseEventKind::Down(MouseButton::Left)
            if matches!(state.mode, ViewMode::Normal | ViewMode::Search) =>
        {
            // A drag whose release never arrived ends here.
            state.scrollbar_drag = None;
            let Some(row) = state.scrollbar_row_at(me.row, me.column) else {
                return false;
            };
            let Some(bar) = state.scrollbar() else {
                return false;
            };
            // A finished selection stays, as it does with the wheel.
            if state.selection.is_some_and(|s| s.dragging) {
                state.selection = None;
                state.dirty = true;
            }
            state.drag_autoscroll = 0;

            let grab = if bar.thumb_contains(row) {
                row - bar.thumb_start
            } else {
                let half = bar.thumb_size / 2;
                let thumb_start = row.saturating_sub(half).min(bar.track_range);
                state.scroll_to(bar.offset_for(thumb_start));
                // Not `half`: near the ends the thumb can't center on the pointer.
                row - thumb_start
            };
            state.scrollbar_drag = Some(ScrollbarDrag { grab, row: me.row });
            true
        }
        // The column is ignored, so the pointer may leave the scrollbar.
        MouseEventKind::Drag(MouseButton::Left) => {
            let Some(drag) = state.scrollbar_drag.as_mut() else {
                return false;
            };
            if drag.row != me.row {
                drag.row = me.row;
                let thumb_start = (me.row as usize).saturating_sub(1 + drag.grab);
                if let Some(bar) = state.scrollbar() {
                    state.scroll_to(bar.offset_for(thumb_start));
                }
            }
            true
        }
        MouseEventKind::Up(MouseButton::Left) => state.scrollbar_drag.take().is_some(),
        _ => false,
    }
}

/// Returns true if the key was consumed by JSON interactive navigation.
fn handle_json_keys(state: &mut ViewerState, code: KeyCode) -> bool {
    // Diagram mode toggle (always available for JSON)
    if code == KeyCode::Char('D')
        && let Some(ref mut jv) = state.json_view
    {
        jv.diagram_mode = !jv.diagram_mode;
        let is_diagram = jv.diagram_mode;
        jv.h_offset = 0;
        state.offset = 0;
        state.rebuild();
        state.set_toast(if is_diagram {
            "Graph view"
        } else {
            "Card explorer"
        });
        return true;
    }

    // Pre-check: is this a JSON navigation key?
    let is_json_key = matches!(
        code,
        KeyCode::Char('j')
            | KeyCode::Down
            | KeyCode::Char('k')
            | KeyCode::Up
            | KeyCode::Enter
            | KeyCode::Char(' ')
            | KeyCode::Char('l')
            | KeyCode::Right
            | KeyCode::Char('h')
            | KeyCode::Left
            | KeyCode::Char('L')
            | KeyCode::Char('H')
    );
    if !is_json_key {
        return false;
    }

    let has_nav = state
        .json_view
        .as_ref()
        .is_some_and(|jv| !jv.navigable.is_empty());
    if !has_nav {
        return false;
    }

    let is_diagram = state.json_view.as_ref().is_some_and(|jv| jv.diagram_mode);

    if is_diagram {
        return handle_json_diagram_keys(state, code);
    }

    let viewport = state.viewport();

    match code {
        KeyCode::Char('j') | KeyCode::Down => {
            let jv = state.json_view.as_mut().unwrap();
            jv.move_cursor(1);
            if let Some(line) = state.json_view.as_ref().and_then(|jv| jv.cursor_line()) {
                if line >= state.offset + viewport {
                    state.offset = line.saturating_sub(viewport / 2);
                } else if line < state.offset {
                    state.offset = line;
                }
            }
            state.dirty = true;
            true
        }
        KeyCode::Char('k') | KeyCode::Up => {
            let jv = state.json_view.as_mut().unwrap();
            jv.move_cursor(-1);
            if let Some(line) = state.json_view.as_ref().and_then(|jv| jv.cursor_line()) {
                if line < state.offset {
                    state.offset = line;
                } else if line >= state.offset + viewport {
                    state.offset = line.saturating_sub(viewport / 2);
                }
            }
            state.dirty = true;
            true
        }
        KeyCode::Enter | KeyCode::Char(' ') => {
            state.json_view.as_mut().unwrap().toggle_current();
            state.rebuild();
            if let Some(line) = state.json_view.as_ref().and_then(|j| j.cursor_line()) {
                let vp = state.viewport();
                let max = state.max_offset();
                if line < state.offset || line >= state.offset + vp {
                    state.offset = line.saturating_sub(vp / 4).min(max);
                }
            }
            true
        }
        KeyCode::Char('l') | KeyCode::Right => {
            let jv = state.json_view.as_mut().unwrap();
            if let Some(path) = jv.cursor_path().map(|s| s.to_string())
                && !jv.expanded.contains(&path)
            {
                jv.cursor_path_save = Some(path.clone());
                jv.expanded.insert(path);
                state.rebuild();
                if let Some(line) = state.json_view.as_ref().and_then(|j| j.cursor_line()) {
                    let vp = state.viewport();
                    let max = state.max_offset();
                    if line < state.offset || line >= state.offset + vp {
                        state.offset = line.saturating_sub(vp / 4).min(max);
                    }
                }
            }
            true
        }
        KeyCode::Char('h') | KeyCode::Left => {
            let jv = state.json_view.as_mut().unwrap();
            if let Some(path) = jv.cursor_path().map(|s| s.to_string())
                && jv.expanded.contains(&path)
            {
                jv.cursor_path_save = Some(path.clone());
                jv.expanded.remove(&path);
                state.rebuild();
            }
            true
        }
        KeyCode::Char('L') => {
            if let Some(ref value) = state.cached_json {
                state.json_view.as_mut().unwrap().expand_all(value);
            }
            state.rebuild();
            if let Some(line) = state.json_view.as_ref().and_then(|j| j.cursor_line()) {
                let vp = state.viewport();
                let max = state.max_offset();
                if line < state.offset || line >= state.offset + vp {
                    state.offset = line.saturating_sub(vp / 4).min(max);
                }
            }
            true
        }
        KeyCode::Char('H') => {
            state.json_view.as_mut().unwrap().collapse_all();
            state.rebuild();
            if let Some(line) = state.json_view.as_ref().and_then(|j| j.cursor_line()) {
                let vp = state.viewport();
                let max = state.max_offset();
                if line < state.offset || line >= state.offset + vp {
                    state.offset = line.saturating_sub(vp / 4).min(max);
                }
            }
            true
        }
        _ => false,
    }
}

/// Graph-aware navigation for diagram mode.
/// j/k: move within current card or to sibling cards
/// l: jump to child card (auto-expand if collapsed)
/// h: jump back to parent card
/// Enter/Space: toggle expand/collapse
fn handle_json_diagram_keys(state: &mut ViewerState, code: KeyCode) -> bool {
    let viewport = state.viewport();
    let content_width = state.content_width();

    match code {
        KeyCode::Char('j') | KeyCode::Down => {
            let jv = state.json_view.as_mut().unwrap();
            // Move to next row within the same card, or to the next card in column
            let cur = jv.cursor;
            if cur + 1 < jv.navigable.len() {
                let cur_card = jv.navigable[cur].card_id.clone();
                // Try next row in same card first
                if jv.navigable[cur + 1].card_id == cur_card {
                    jv.cursor = cur + 1;
                } else {
                    // Jump to next card in the same column or just next navigable
                    let cur_x = jv.navigable[cur].nav_x;
                    // Find next item with same nav_x (same column)
                    let next = jv.navigable[cur + 1..]
                        .iter()
                        .position(|n| n.nav_x == cur_x && n.card_id != cur_card)
                        .map(|p| cur + 1 + p);
                    jv.cursor = next.unwrap_or(cur + 1);
                }
            }
            diagram_rebuild_and_scroll(state, viewport, content_width);
            true
        }
        KeyCode::Char('k') | KeyCode::Up => {
            let jv = state.json_view.as_mut().unwrap();
            let cur = jv.cursor;
            if cur > 0 {
                let cur_card = jv.navigable[cur].card_id.clone();
                // Try prev row in same card first
                if jv.navigable[cur - 1].card_id == cur_card {
                    jv.cursor = cur - 1;
                } else {
                    // Jump to prev card in same column
                    let cur_x = jv.navigable[cur].nav_x;
                    let prev = jv.navigable[..cur]
                        .iter()
                        .rposition(|n| n.nav_x == cur_x && n.card_id != cur_card);
                    if let Some(p) = prev {
                        // Jump to the last row of that card
                        let target_card = jv.navigable[p].card_id.clone();
                        let last_in_card = jv.navigable[p..]
                            .iter()
                            .rposition(|n| n.card_id == target_card)
                            .map(|r| p + r)
                            .unwrap_or(p);
                        jv.cursor = last_in_card;
                    } else {
                        jv.cursor = cur - 1;
                    }
                }
            }
            diagram_rebuild_and_scroll(state, viewport, content_width);
            true
        }
        KeyCode::Char('l') | KeyCode::Right => {
            // Jump to child card. Auto-expand if collapsed.
            let jv = state.json_view.as_mut().unwrap();
            let cur = jv.cursor;
            let path = jv.navigable[cur].path.clone();
            let child_idx = jv.navigable[cur].child_nav_index;
            let mut just_expanded = false;

            if let Some(target) = child_idx {
                // Already expanded — jump to child
                jv.cursor = target;
                if let Some(p) = jv.cursor_path().map(|s| s.to_string()) {
                    jv.cursor_path_save = Some(p);
                }
            } else if !path.is_empty() && !jv.expanded.contains(&path) {
                // Expand — after rebuild we'll jump to child
                jv.cursor_path_save = Some(path.clone());
                jv.expanded.insert(path);
                just_expanded = true;
            } else {
                return true; // Nothing to do
            }

            diagram_rebuild_and_scroll(state, viewport, content_width);

            // After expanding, cursor is restored to the parent row.
            // Now jump to the newly created child.
            if just_expanded {
                let jv = state.json_view.as_mut().unwrap();
                let cur = jv.cursor;
                if cur < jv.navigable.len()
                    && let Some(target) = jv.navigable[cur].child_nav_index
                {
                    jv.cursor = target;
                    if let Some(p) = jv.cursor_path().map(|s| s.to_string()) {
                        jv.cursor_path_save = Some(p);
                    }
                    diagram_rebuild_and_scroll(state, viewport, content_width);
                }
            }
            true
        }
        KeyCode::Char('h') | KeyCode::Left => {
            // Jump to parent card
            let jv = state.json_view.as_mut().unwrap();
            let cur = jv.cursor;
            if let Some(parent_idx) = jv.navigable[cur].parent_nav_index {
                jv.cursor = parent_idx;
                if let Some(p) = jv.cursor_path().map(|s| s.to_string()) {
                    jv.cursor_path_save = Some(p);
                }
            }
            diagram_rebuild_and_scroll(state, viewport, content_width);
            true
        }
        KeyCode::Enter | KeyCode::Char(' ') => {
            state.json_view.as_mut().unwrap().toggle_current();
            diagram_rebuild_and_scroll(state, viewport, content_width);
            true
        }
        KeyCode::Char('L') => {
            if let Some(ref value) = state.cached_json {
                state.json_view.as_mut().unwrap().expand_all(value);
            }
            diagram_rebuild_and_scroll(state, viewport, content_width);
            true
        }
        KeyCode::Char('H') => {
            state.json_view.as_mut().unwrap().collapse_all();
            let jv = state.json_view.as_mut().unwrap();
            jv.h_offset = 0;
            diagram_rebuild_and_scroll(state, viewport, content_width);
            true
        }
        _ => false,
    }
}

/// Rebuild diagram, auto-pan horizontally and vertically to follow cursor.
fn diagram_rebuild_and_scroll(state: &mut ViewerState, viewport: usize, content_width: usize) {
    // Save cursor path for restore after rebuild
    {
        let jv = state.json_view.as_mut().unwrap();
        if let Some(p) = jv.cursor_path().map(|s| s.to_string()) {
            jv.cursor_path_save = Some(p);
        }
    }

    state.rebuild();

    // Auto-pan horizontally to keep focused card visible.
    // Card positions (nav_x, card_width) are layout-determined and don't
    // depend on h_offset, so we can compute the correct offset from the
    // first rebuild. Only re-render if h_offset actually changed (since
    // h_offset controls horizontal clipping of the canvas output).
    let jv = state.json_view.as_mut().unwrap();
    if let Some(nav) = jv.navigable.get(jv.cursor) {
        let card_left = nav.nav_x;
        let card_right = nav.nav_x + nav.card_width;
        let margin = 4usize;
        let old_h_offset = jv.h_offset;

        if card_left < jv.h_offset + margin {
            jv.h_offset = card_left.saturating_sub(margin);
        } else if card_right + margin > jv.h_offset + content_width {
            jv.h_offset = (card_right + margin).saturating_sub(content_width);
        }

        if jv.h_offset != old_h_offset {
            state.rebuild();
        }
    }

    // Auto-scroll vertically
    if let Some(line) = state.json_view.as_ref().and_then(|j| j.cursor_line()) {
        let max = state.max_offset();
        if line < state.offset {
            state.offset = line.saturating_sub(2);
        } else if line >= state.offset + viewport {
            state.offset = line.saturating_sub(viewport / 2).min(max);
        }
    }

    state.dirty = true;
}

fn handle_normal(state: &mut ViewerState, code: KeyCode, mods: KeyModifiers) -> bool {
    // The highlight outlives the copy, and clicking it away would run a click
    // action, so Esc dismisses it. Comes before the slide and JSON handlers so
    // it works the same there.
    if code == KeyCode::Esc && state.selection.take().is_some() {
        state.drag_autoscroll = 0;
        state.dirty = true;
        return false;
    }

    let viewport = state.viewport();
    let max_offset = state.max_offset();

    if state.slide_mode {
        return handle_slide_keys(state, code);
    }

    // Interactive JSON: intercept j/k/Enter/h/l for node navigation
    if state.json_view.is_some() && handle_json_keys(state, code) {
        return false;
    }

    match code {
        KeyCode::Char('q') => return true,
        KeyCode::Esc => {
            if state.search.has_results() {
                state.search.clear();
            } else {
                return true;
            }
        }

        // Theme toggle
        KeyCode::Char('t') => {
            state.toggle_theme();
        }

        // Line numbers toggle
        KeyCode::Char('l') => {
            state.line_numbers = !state.line_numbers;
            state.rebuild();
            state.set_toast(if state.line_numbers {
                "Line numbers ON"
            } else {
                "Line numbers OFF"
            });
        }

        // Mouse capture toggle
        KeyCode::Char('m') => {
            let mut stdout = io::stdout();
            if state.mouse_captured {
                let _ = execute!(stdout, DisableMouseCapture);
                state.mouse_captured = false;
                if state.cursor_on_clickable {
                    let _ = queue!(stdout, Print("\x1b]22;default\x07"));
                    let _ = stdout.flush();
                    state.cursor_on_clickable = false;
                }
                // App-level selection needs mouse events; drop any active one.
                state.selection = None;
                state.scrollbar_drag = None;
                state.set_toast("Mouse capture OFF — native terminal select");
            } else {
                let _ = execute!(stdout, EnableMouseCapture);
                state.mouse_captured = true;
                state.set_toast("Mouse capture ON — drag to select");
            }
        }

        // Search
        KeyCode::Char('/') => {
            reset_cursor_shape(state);
            state.set_mode(ViewMode::Search);
            state.search.input_active = true;
            state.search.input_buf.clear();
        }
        KeyCode::Char('n') if state.search.has_results() => {
            state.search.next();
            state.scroll_to_match();
        }
        KeyCode::Char('N') if state.search.has_results() => {
            state.search.prev();
            state.scroll_to_match();
        }

        // TOC
        KeyCode::Char('o') if !state.toc_entries.is_empty() => {
            reset_cursor_shape(state);
            state.toc_selected = 0;
            state.toc_scroll = 0;
            // Try to select the heading closest to current offset
            for (i, entry) in state.toc_entries.iter().enumerate() {
                if entry.line_idx <= state.offset {
                    state.toc_selected = i;
                }
            }
            // Ensure scroll shows the selected entry
            let viewport = state.viewport();
            let count = state.toc_entries.len();
            let box_h = (count + 2).min(viewport.saturating_sub(4));
            let visible_entries = box_h.saturating_sub(2);
            if visible_entries > 0 && state.toc_selected >= visible_entries {
                state.toc_scroll = state.toc_selected - visible_entries + 1;
            }
            state.set_mode(ViewMode::Toc);
        }

        // Link picker
        KeyCode::Char('f') if !state.link_entries.is_empty() => {
            reset_cursor_shape(state);
            state.link_selected = 0;
            state.link_scroll = 0;
            state.set_mode(ViewMode::LinkPicker);
        }

        // Reminders
        KeyCode::Char('r') => {
            if state.reminder_entries.is_empty() {
                state.set_toast(if state.json_view.is_some() {
                    "JSON files have no reminders"
                } else if state.labels.is_empty() {
                    "Labels are turned off"
                } else {
                    "No labels such as TODO: in this document"
                });
            } else {
                reset_cursor_shape(state);
                // Start at the first label that is on screen or below it
                let count = state.reminder_entries.len();
                let selected = state
                    .reminder_entries
                    .iter()
                    .position(|entry| entry.line_idx >= state.offset)
                    .unwrap_or(count - 1);
                state.reminder_selected = selected;
                state.reminder_scroll = 0;
                state.clamp_reminders();
                state.set_mode(ViewMode::Reminders);
            }
        }

        // Fuzzy heading search
        KeyCode::Char(':') if !state.toc_entries.is_empty() => {
            reset_cursor_shape(state);
            state.fuzzy_input.clear();
            state.fuzzy_selected = 0;
            state.fuzzy_scroll = 0;
            state.set_mode(ViewMode::FuzzyHeading);
        }

        // File picker
        KeyCode::Char('p') => {
            state.open_file_picker();
        }

        // Copy full document
        KeyCode::Char('Y') => {
            let text = state.full_text();
            if copy_to_clipboard(&text).is_ok() {
                state.set_toast("Document copied");
            }
        }

        // Code block copy
        KeyCode::Char('c') => {
            if let Some(block_id) = state.find_code_block_at_offset()
                && let Some(block) = state.doc_info.code_blocks.get(block_id)
                && copy_to_clipboard(&block.content).is_ok()
            {
                state.set_toast("Code block copied");
            }
        }

        // Heading jumps: [ prev, ] next
        KeyCode::Char('[') => {
            let headings = state.heading_lines();
            if let Some(&target) = headings.iter().rev().find(|&&h| h < state.offset) {
                state.offset = target.min(max_offset);
            }
        }
        KeyCode::Char(']') => {
            let headings = state.heading_lines();
            if let Some(&target) = headings.iter().find(|&&h| h > state.offset) {
                state.offset = target.min(max_offset);
            }
        }

        // Changes since the file was opened: { prev, } next
        KeyCode::Char('{') => state.jump_to_change(false),
        KeyCode::Char('}') => state.jump_to_change(true),
        KeyCode::Char('x') => state.clear_changes(),

        // File switching
        KeyCode::Tab if state.files.len() > 1 => {
            let next = state
                .current_file_idx
                .map_or(0, |idx| (idx + 1) % state.files.len());
            state.switch_file(next);
        }
        KeyCode::BackTab if state.files.len() > 1 => {
            let prev = state
                .current_file_idx
                .filter(|&idx| idx > 0)
                .unwrap_or(state.files.len())
                - 1;
            state.switch_file(prev);
        }
        KeyCode::Backspace => {
            if let Some((file_idx, offset)) = state.nav_history.pop() {
                state.switch_file(file_idx);
                state.offset = offset.min(state.max_offset());
                state.set_toast("Back");
            }
        }

        // Navigation
        KeyCode::Down | KeyCode::Char('j') => {
            state.offset = (state.offset + 1).min(max_offset);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            state.offset = state.offset.saturating_sub(1);
        }
        KeyCode::Left | KeyCode::Char('<') => state.scroll_sideways(-H_KEY_STEP),
        KeyCode::Right | KeyCode::Char('>') => state.scroll_sideways(H_KEY_STEP),
        KeyCode::Char(' ') | KeyCode::PageDown => {
            state.offset = (state.offset + viewport).min(max_offset);
        }
        KeyCode::Char('d') if mods.is_empty() || mods == KeyModifiers::CONTROL => {
            state.offset = (state.offset + viewport / 2).min(max_offset);
        }
        KeyCode::Char('u') if mods.is_empty() || mods == KeyModifiers::CONTROL => {
            state.offset = state.offset.saturating_sub(viewport / 2);
        }
        KeyCode::Char('b') | KeyCode::PageUp => {
            state.offset = state.offset.saturating_sub(viewport);
        }
        KeyCode::Char('g') | KeyCode::Home => {
            state.offset = 0;
        }
        KeyCode::Char('G') | KeyCode::End => {
            state.offset = max_offset;
        }
        _ => {}
    }
    false
}

/// Columns to scroll sideways per key press and per step of the mouse wheel.
const H_KEY_STEP: isize = 8;
const H_WHEEL_STEP: isize = 4;

fn handle_slide_keys(state: &mut ViewerState, code: KeyCode) -> bool {
    let num_slides = state.slide_boundaries.len().max(1);
    match code {
        KeyCode::Char('q') | KeyCode::Esc => return true,
        KeyCode::Right
        | KeyCode::Char(' ')
        | KeyCode::Char('l')
        | KeyCode::Char('j')
        | KeyCode::Down
        | KeyCode::PageDown
            if state.current_slide + 1 < num_slides =>
        {
            state.go_to_slide(state.current_slide + 1);
        }
        KeyCode::Left
        | KeyCode::Char('h')
        | KeyCode::Char('k')
        | KeyCode::Up
        | KeyCode::PageUp
        | KeyCode::Char('b') => {
            state.go_to_slide(state.current_slide.saturating_sub(1));
        }
        KeyCode::Char('g') | KeyCode::Home => {
            state.go_to_slide(0);
        }
        KeyCode::Char('G') | KeyCode::End => {
            state.go_to_slide(num_slides.saturating_sub(1));
        }
        KeyCode::Char('<') => state.scroll_sideways(-H_KEY_STEP),
        KeyCode::Char('>') => state.scroll_sideways(H_KEY_STEP),
        KeyCode::Char('{') => state.jump_to_change(false),
        KeyCode::Char('}') => state.jump_to_change(true),
        KeyCode::Char('x') => state.clear_changes(),
        KeyCode::Char('t') => {
            state.toggle_theme();
        }
        KeyCode::Char('p') => {
            state.open_file_picker();
        }
        _ => {}
    }
    false
}

fn handle_search(state: &mut ViewerState, code: KeyCode) {
    match code {
        KeyCode::Esc => {
            state.search.input_active = false;
            state.search.input_buf.clear();
            state.set_mode(ViewMode::Normal);
        }
        KeyCode::Enter => {
            state.search.input_active = false;
            state.search.execute(&state.wrapped);
            state.search.jump_nearest(state.offset);
            state.scroll_to_match();
            state.set_mode(ViewMode::Normal);
        }
        KeyCode::Backspace => {
            state.search.input_buf.pop();
        }
        KeyCode::Char(c) => {
            state.search.input_buf.push(c);
        }
        _ => {}
    }
}

fn handle_toc(state: &mut ViewerState, code: KeyCode) {
    let count = state.toc_entries.len();
    if count == 0 {
        state.set_mode(ViewMode::Normal);
        return;
    }

    let visible_entries = state.list_visible_entries(count);

    match code {
        KeyCode::Esc | KeyCode::Char('o') | KeyCode::Char('q') => {
            state.set_mode(ViewMode::Normal);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            state.toc_selected = state.toc_selected.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') if state.toc_selected + 1 < count => {
            state.toc_selected += 1;
        }
        KeyCode::PageUp => {
            state.toc_selected = state.toc_selected.saturating_sub(visible_entries);
        }
        KeyCode::PageDown => {
            state.toc_selected = (state.toc_selected + visible_entries).min(count - 1);
        }
        KeyCode::Home | KeyCode::Char('g') => {
            state.toc_selected = 0;
        }
        KeyCode::End | KeyCode::Char('G') => {
            state.toc_selected = count.saturating_sub(1);
        }
        KeyCode::Enter => {
            let target = state.toc_entries[state.toc_selected].line_idx;
            let max = state.max_offset();
            state.offset = target.min(max);
            state.set_mode(ViewMode::Normal);
        }
        _ => {}
    }

    // Update scroll to keep selection visible
    if state.toc_selected >= state.toc_scroll + visible_entries {
        state.toc_scroll = state.toc_selected - visible_entries + 1;
    } else if state.toc_selected < state.toc_scroll {
        state.toc_scroll = state.toc_selected;
    }
}

/// Convert heading text to a GitHub-style anchor slug.
/// Note: when duplicate headings exist, callers match the first occurrence.
fn heading_to_slug(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut prev_hyphen = false;
    for c in text.chars() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                result.push(lc);
            }
            prev_hyphen = false;
        } else if (c == ' ' || c == '-') && !prev_hyphen && !result.is_empty() {
            result.push('-');
            prev_hyphen = true;
        }
    }
    // Trim trailing hyphen
    if result.ends_with('-') {
        result.pop();
    }
    result
}

/// Open a URL externally, navigate to an anchor heading, open a local file, or block unsupported schemes.
fn dispatch_link(state: &mut ViewerState, url: &str) {
    if url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:") {
        let opened = open::that(url);
        // The opener may have written to the terminal
        state.screen.invalidate();
        match opened {
            Ok(_) => state.set_toast(format!("Opened: {}", url)),
            Err(e) => state.set_toast(format!("Failed to open: {}", e)),
        }
    } else if let Some(anchor) = url.strip_prefix('#') {
        navigate_to_anchor(state, anchor);
    } else if let Some(resolved) = resolve_local_link(state, url) {
        let (path, anchor) = resolved;
        match state.open_path(Path::new(&path)) {
            Ok(()) => {
                if let Some(anchor) = anchor {
                    navigate_to_anchor(state, &anchor);
                }
            }
            Err(e) => state.set_toast(format!("Failed to open {}: {}", url, e)),
        }
    } else {
        state.set_toast(format!("Blocked: unsupported URL scheme in '{}'", url));
    }
}

/// Navigate to a heading anchor within the current document.
fn navigate_to_anchor(state: &mut ViewerState, anchor: &str) {
    if let Some(entry) = state
        .toc_entries
        .iter()
        .find(|e| heading_to_slug(&e.text) == anchor)
    {
        let target = entry.line_idx;
        let max = state.max_offset();
        state.offset = target.min(max);
        state.set_toast(format!("Jumped to: #{}", anchor));
    } else {
        state.set_toast(format!("Heading not found: #{}", anchor));
    }
}

/// Resolve a relative link to a local file path and optional anchor fragment.
/// Returns `None` if the link doesn't point to an existing local file.
fn resolve_local_link(state: &ViewerState, url: &str) -> Option<(String, Option<String>)> {
    // Split off an optional #anchor fragment
    let (file_part, anchor) = match url.split_once('#') {
        Some((f, a)) => (f, Some(a.to_string())),
        None => (url, None),
    };

    // Must have a file part (not just "#anchor", which is handled earlier)
    if file_part.is_empty() {
        return None;
    }

    // Resolve relative to the directory of the current file
    let base_dir = std::path::Path::new(&state.filename)
        .parent()
        .unwrap_or(std::path::Path::new("."));
    let resolved = base_dir.join(file_part);

    // Only open files that actually exist on disk
    if resolved.is_file() {
        let canonical = resolved.canonicalize().unwrap_or(resolved.clone());
        Some((canonical.to_string_lossy().into_owned(), anchor))
    } else {
        None
    }
}

/// Reset the cursor shape to default if it was changed for a link hover.
fn reset_cursor_shape(state: &mut ViewerState) {
    if state.cursor_on_clickable {
        state.cursor_on_clickable = false;
        let mut stdout = io::stdout();
        let _ = queue!(stdout, Print("\x1b]22;default\x07"));
        let _ = stdout.flush();
    }
}

fn handle_link_picker(state: &mut ViewerState, code: KeyCode) {
    let count = state.link_entries.len();
    if count == 0 {
        state.set_mode(ViewMode::Normal);
        return;
    }

    // Clamp in case file reload shrunk the link list while picker is open
    state.link_selected = state.link_selected.min(count - 1);

    let visible_entries = state.link_picker_visible_entries();

    match code {
        KeyCode::Esc => {
            state.set_mode(ViewMode::Normal);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            state.link_selected = state.link_selected.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') if state.link_selected + 1 < count => {
            state.link_selected += 1;
        }
        KeyCode::PageUp => {
            state.link_selected = state.link_selected.saturating_sub(visible_entries);
        }
        KeyCode::PageDown => {
            state.link_selected = (state.link_selected + visible_entries).min(count - 1);
        }
        KeyCode::Home | KeyCode::Char('g') => {
            state.link_selected = 0;
        }
        KeyCode::End | KeyCode::Char('G') => {
            state.link_selected = count.saturating_sub(1);
        }
        KeyCode::Enter => {
            if let Some(entry) = state.link_entries.get(state.link_selected) {
                let url = entry.url.clone();
                dispatch_link(state, &url);
            }
            state.set_mode(ViewMode::Normal);
        }
        _ => {}
    }

    // Update scroll to keep selection visible
    if state.link_selected >= state.link_scroll + visible_entries {
        state.link_scroll = state.link_selected - visible_entries + 1;
    } else if state.link_selected < state.link_scroll {
        state.link_scroll = state.link_selected;
    }
}

fn handle_reminders(state: &mut ViewerState, code: KeyCode) {
    let count = state.reminder_entries.len();
    if count == 0 {
        state.set_mode(ViewMode::Normal);
        return;
    }

    let visible_entries = state.reminders_visible_entries();

    match code {
        KeyCode::Esc | KeyCode::Char('r') | KeyCode::Char('q') => {
            state.set_mode(ViewMode::Normal);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            state.reminder_selected = state.reminder_selected.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') if state.reminder_selected + 1 < count => {
            state.reminder_selected += 1;
        }
        KeyCode::PageUp => {
            state.reminder_selected = state.reminder_selected.saturating_sub(visible_entries);
        }
        KeyCode::PageDown => {
            state.reminder_selected = (state.reminder_selected + visible_entries).min(count - 1);
        }
        KeyCode::Home | KeyCode::Char('g') => {
            state.reminder_selected = 0;
        }
        KeyCode::End | KeyCode::Char('G') => {
            state.reminder_selected = count - 1;
        }
        KeyCode::Enter => {
            let target = state.reminder_entries[state.reminder_selected].line_idx;
            state.offset = target.min(state.max_offset());
            state.set_mode(ViewMode::Normal);
        }
        _ => {}
    }

    state.clamp_reminders();
}

fn handle_fuzzy(state: &mut ViewerState, code: KeyCode, mods: KeyModifiers) {
    let viewport = state.viewport();
    let max_visible = viewport.saturating_sub(6).max(1);

    // Ctrl+n / Ctrl+p for navigation without conflicting with typing
    let is_nav_down = code == KeyCode::Down
        || code == KeyCode::PageDown
        || (code == KeyCode::Char('n') && mods.contains(KeyModifiers::CONTROL));
    let is_nav_up = code == KeyCode::Up
        || code == KeyCode::PageUp
        || (code == KeyCode::Char('p') && mods.contains(KeyModifiers::CONTROL));

    if is_nav_up {
        let step = if code == KeyCode::PageUp {
            max_visible
        } else {
            1
        };
        state.fuzzy_selected = state.fuzzy_selected.saturating_sub(step);
    } else if is_nav_down {
        let step = if code == KeyCode::PageDown {
            max_visible
        } else {
            1
        };
        state.fuzzy_selected += step;
        // Will be clamped below
    } else {
        match code {
            KeyCode::Esc => {
                state.set_mode(ViewMode::Normal);
                return;
            }
            KeyCode::Char(c) => {
                state.fuzzy_input.push(c);
                state.fuzzy_selected = 0;
                state.fuzzy_scroll = 0;
            }
            KeyCode::Backspace => {
                state.fuzzy_input.pop();
                state.fuzzy_selected = 0;
                state.fuzzy_scroll = 0;
            }
            KeyCode::Enter => {
                let filtered = fuzzy_filter(&state.toc_entries, &state.fuzzy_input);
                if let Some(entry) = filtered.get(state.fuzzy_selected) {
                    let target = entry.line_idx;
                    let max = state.max_offset();
                    state.offset = target.min(max);
                }
                state.set_mode(ViewMode::Normal);
                return;
            }
            _ => {}
        }
    }

    // Clamp selected to filtered results and update scroll
    let count = fuzzy_filter(&state.toc_entries, &state.fuzzy_input).len();
    if count == 0 {
        state.fuzzy_selected = 0;
        state.fuzzy_scroll = 0;
    } else {
        state.fuzzy_selected = state.fuzzy_selected.min(count - 1);
        let visible = count.min(max_visible);
        if state.fuzzy_selected >= state.fuzzy_scroll + visible {
            state.fuzzy_scroll = state.fuzzy_selected - visible + 1;
        } else if state.fuzzy_selected < state.fuzzy_scroll {
            state.fuzzy_scroll = state.fuzzy_selected;
        }
    }
}

fn fuzzy_filter(entries: &[TocEntry], query: &str) -> Vec<TocEntry> {
    if query.is_empty() {
        return entries.to_vec();
    }
    let q = query.to_lowercase();
    entries
        .iter()
        .filter(|e| e.text.to_lowercase().contains(&q))
        .cloned()
        .collect()
}

/// Handles a key in the file picker. Returns true to quit.
///
/// Every plain character is search input, so commands need a modifier or a
/// non-character key.
fn handle_file_picker(state: &mut ViewerState, code: KeyCode, mods: KeyModifiers) -> bool {
    let page = state.file_picker_visible_entries();
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let Some(picker) = state.file_picker.as_mut() else {
        state.set_mode(ViewMode::Normal);
        return false;
    };

    match code {
        KeyCode::Esc => {
            if state.current_file_idx.is_none() {
                return true;
            }
            state.close_file_picker();
        }
        KeyCode::Enter => match picker.selected_path() {
            Some(path) => match state.open_path(&path) {
                Ok(()) => state.close_file_picker(),
                Err(e) => state.set_toast(format!("Failed to open: {e}")),
            },
            None => state.set_toast("No file selected"),
        },
        KeyCode::Down => picker.move_down(1),
        KeyCode::Up => picker.move_up(1),
        KeyCode::Char('n') if ctrl => picker.move_down(1),
        KeyCode::Char('p') if ctrl => picker.move_up(1),
        KeyCode::PageDown => picker.move_down(page),
        KeyCode::PageUp => picker.move_up(page),
        KeyCode::Home => picker.move_home(),
        KeyCode::End => picker.move_end(),
        KeyCode::F(5) => picker.refresh(),
        KeyCode::Backspace => picker.backspace(),
        KeyCode::Char('u') if ctrl => picker.clear(),
        // AltGr is reported as Ctrl+Alt on Windows and types a character.
        KeyCode::Char(c) if ctrl == mods.contains(KeyModifiers::ALT) => picker.push(c),
        _ => {}
    }
    false
}

// ── Search state ────────────────────────────────────────────────────────────

struct SearchMatch {
    line: usize,
    start: usize,
    end: usize,
}

struct SearchState {
    query: String,
    input_buf: String,
    matches: Vec<SearchMatch>,
    current_idx: usize,
    input_active: bool,
    use_regex: bool,
}

impl SearchState {
    fn new() -> Self {
        Self {
            query: String::new(),
            input_buf: String::new(),
            matches: Vec::new(),
            current_idx: 0,
            input_active: false,
            use_regex: false,
        }
    }

    fn execute(&mut self, lines: &[Line]) {
        self.query = self.input_buf.clone();
        // Auto-detect regex: if the query contains regex metacharacters
        self.use_regex = self.query.contains('\\')
            || self.query.contains('[')
            || self.query.contains('(')
            || self.query.contains('+')
            || self.query.contains('*')
            || self.query.contains('?')
            || self.query.contains('^')
            || self.query.contains('$')
            || self.query.contains('|');

        if self.use_regex
            && let Ok(re) = regex::RegexBuilder::new(&self.query)
                .case_insensitive(true)
                .build()
        {
            self.find_matches_regex(lines, &re);
            return;
        }
        self.find_matches_literal(lines);
    }

    fn find_matches(&mut self, lines: &[Line]) {
        if self.query.is_empty() {
            return;
        }
        if self.use_regex
            && let Ok(re) = regex::RegexBuilder::new(&self.query)
                .case_insensitive(true)
                .build()
        {
            self.find_matches_regex(lines, &re);
            return;
        }
        self.find_matches_literal(lines);
    }

    fn find_matches_literal(&mut self, lines: &[Line]) {
        self.matches.clear();
        self.current_idx = 0;
        if self.query.is_empty() {
            return;
        }
        let query_lower = self.query.to_lowercase();
        let qbyte_len = query_lower.len();
        let qchar_len = query_lower.chars().count();
        for (line_idx, line) in lines.iter().enumerate() {
            let text: String = line.spans.iter().map(|s| s.text.as_str()).collect();
            let text_lower = text.to_lowercase();
            let mut pos = 0;
            while pos < text_lower.len() {
                if let Some(found) = text_lower[pos..].find(&query_lower) {
                    let byte_start = pos + found;
                    let char_start = text_lower[..byte_start].chars().count();
                    self.matches.push(SearchMatch {
                        line: line_idx,
                        start: char_start,
                        end: char_start + qchar_len,
                    });
                    pos = byte_start + qbyte_len;
                } else {
                    break;
                }
            }
        }
    }

    fn find_matches_regex(&mut self, lines: &[Line], re: &regex::Regex) {
        self.matches.clear();
        self.current_idx = 0;
        for (line_idx, line) in lines.iter().enumerate() {
            let text: String = line.spans.iter().map(|s| s.text.as_str()).collect();
            for mat in re.find_iter(&text) {
                let char_start = text[..mat.start()].chars().count();
                let char_end = text[..mat.end()].chars().count();
                if char_start < char_end {
                    self.matches.push(SearchMatch {
                        line: line_idx,
                        start: char_start,
                        end: char_end,
                    });
                }
            }
        }
    }

    fn jump_nearest(&mut self, viewport_offset: usize) {
        if let Some(idx) = self.matches.iter().position(|m| m.line >= viewport_offset) {
            self.current_idx = idx;
        } else if !self.matches.is_empty() {
            self.current_idx = 0;
        }
    }

    fn next(&mut self) {
        if !self.matches.is_empty() {
            self.current_idx = (self.current_idx + 1) % self.matches.len();
        }
    }

    fn prev(&mut self) {
        if !self.matches.is_empty() {
            self.current_idx = self
                .current_idx
                .checked_sub(1)
                .unwrap_or(self.matches.len() - 1);
        }
    }

    fn current_line(&self) -> Option<usize> {
        self.matches.get(self.current_idx).map(|m| m.line)
    }

    fn has_results(&self) -> bool {
        !self.query.is_empty()
    }

    fn clear(&mut self) {
        self.query.clear();
        self.matches.clear();
        self.current_idx = 0;
    }

    fn highlights_for_line(&self, line_idx: usize) -> Vec<(usize, usize, bool)> {
        self.matches
            .iter()
            .enumerate()
            .filter(|(_, m)| m.line == line_idx)
            .map(|(i, m)| (m.start, m.end, i == self.current_idx))
            .collect()
    }
}

fn scroll_to_match(search: &SearchState, offset: &mut usize, viewport: usize, max_offset: usize) {
    if let Some(target) = search.current_line()
        && (target < *offset || target >= *offset + viewport)
    {
        *offset = target.saturating_sub(viewport / 3).min(max_offset);
    }
}

// ── File watcher ────────────────────────────────────────────────────────────

fn setup_file_watcher(
    path: &str,
    tx: &mpsc::Sender<Result<notify::Event, notify::Error>>,
) -> Option<notify::RecommendedWatcher> {
    use notify::{RecursiveMode, Watcher};
    let tx = tx.clone();
    let mut watcher = notify::RecommendedWatcher::new(
        move |res| {
            let _ = tx.send(res);
        },
        notify::Config::default(),
    )
    .ok()?;
    watcher
        .watch(std::path::Path::new(path), RecursiveMode::NonRecursive)
        .ok()?;
    Some(watcher)
}

// ── Clipboard ───────────────────────────────────────────────────────────────

// Unreachable under `cfg(test)`, where `copy_to_clipboard` diverts to
// `TEST_CLIPBOARD`. Kept compiled rather than `cfg`'d out so it stays
// type-checked by `cargo test`.
#[cfg_attr(test, allow(dead_code))]
fn run_clipboard_cmd(cmd: &str, args: &[&str], text: &str) -> io::Result<()> {
    let mut child = std::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    // Drop stdin (already taken above) to signal EOF, then wait with timeout
    let timeout = std::time::Duration::from_secs(5);
    let start = std::time::Instant::now();
    loop {
        match child.try_wait()? {
            Some(status) => {
                if status.success() {
                    return Ok(());
                } else {
                    return Err(io::Error::other(format!("{cmd} exited with {status}")));
                }
            }
            None => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Clipboard command timed out",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Records what the last `copy_to_clipboard` call would have copied.
    ///
    /// Under `cfg(test)` the clipboard is a thread-local instead of the system
    /// pasteboard, so tests can assert on copy behaviour without shelling out to
    /// `pbcopy`/`xclip` — and without clobbering the pasteboard of whoever is
    /// running `cargo test`.
    static TEST_CLIPBOARD: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

fn copy_to_clipboard(text: &str) -> io::Result<()> {
    #[cfg(test)]
    {
        TEST_CLIPBOARD.with(|c| *c.borrow_mut() = Some(text.to_string()));
        Ok(())
    }
    #[cfg(all(target_os = "macos", not(test)))]
    {
        run_clipboard_cmd("pbcopy", &[], text)
    }
    #[cfg(all(not(target_os = "macos"), not(test)))]
    {
        // xclip and xsel need an X server, which a Wayland session may not have.
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && run_clipboard_cmd("wl-copy", &[], text).is_ok()
        {
            return Ok(());
        }
        if run_clipboard_cmd("xclip", &["-selection", "clipboard"], text).is_ok() {
            return Ok(());
        }
        if run_clipboard_cmd("xsel", &["--clipboard"], text).is_ok() {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No clipboard tool found",
        ))
    }
}

// ── Rendering ───────────────────────────────────────────────────────────────

/// Deletes the images of the last frame on terminals with the Kitty protocol.
/// Kept out of the frame, which can't be diffed if it has image escapes.
fn clear_image_placements(out: &mut impl Write, state: &mut ViewerState) -> io::Result<()> {
    if std::mem::take(&mut state.images_on_screen) {
        match state.image_cache.protocol() {
            crate::image::ImageProtocol::Kitty => crate::image::kitty_delete_all(out)?,
            crate::image::ImageProtocol::KittyUnicode => {
                crate::image::kitty_unicode_delete_all(out)?;
                state.image_cache.reset_kitty_unicode_placements();
            }
            _ => {}
        }
    }
    Ok(())
}

/// Draws the complete screen. The result goes through `Screen::present`, which
/// leaves out what is already on the terminal.
fn render_frame(stdout: &mut impl Write, state: &mut ViewerState) -> io::Result<()> {
    let width = state.cols as usize;
    let viewport = state.viewport();
    let content_width = state.content_width();
    let theme = &state.theme;

    // Upload any pending images (transmitted once, placed cheaply per-frame).
    // Skip image rendering entirely when an overlay is visible so
    // images don't bleed through the overlay.
    let suppress_images = !matches!(state.mode, ViewMode::Normal | ViewMode::Search);
    if !suppress_images {
        match state.image_cache.protocol() {
            crate::image::ImageProtocol::Kitty => {
                state.image_cache.transmit_pending_kitty(stdout)?;
            }
            crate::image::ImageProtocol::KittyUnicode => {
                state.image_cache.transmit_pending_kitty_unicode(stdout)?;
            }
            _ => {}
        }
    }

    // Determine the line range visible in the current slide (or the full
    // document when slide mode is off).  `slide_start` replaces the per-row
    // boundary lookups, and `slide_end` gates every `wrapped.get()` so content
    // from the next slide never bleeds into the viewport.
    let (slide_start, slide_end) = state.visible_line_window();

    let scrollbar = state.scrollbar();

    // Title
    let title = sanitize_for_terminal(&state.filename);
    let file_label = match state.current_file_idx {
        Some(idx) if state.files.len() > 1 => {
            format!(" {} [{}/{}] ", title, idx + 1, state.files.len())
        }
        _ => format!(" {} ", title),
    };
    let file_label_len = file_label.chars().count();
    let top_fill = width.saturating_sub(3 + file_label_len);

    queue!(
        stdout,
        MoveTo(0, 0),
        SetBackgroundColor(theme.bg),
        SetForegroundColor(theme.border),
        Print("╭─"),
        SetForegroundColor(theme.title),
        Print(&file_label),
        SetForegroundColor(theme.border),
        Print(format!("{}╮", "─".repeat(top_fill))),
        SetAttribute(Attribute::Reset),
    )?;

    // Content
    for row in 0..viewport {
        queue!(stdout, MoveTo(0, (row + 1) as u16))?;

        let line_idx = slide_start + row;
        let line = state.wrapped.get(line_idx).filter(|_| line_idx < slide_end);

        // The blank columns next to the borders show where a line goes on
        let h_overflow = line.map_or(0, |line| state.h_overflow(line));
        let h_shift = state.h_offset.min(h_overflow);
        let more_left = if h_shift > 0 { "‹" } else { " " };
        let more_right = if h_shift < h_overflow { "›" } else { " " };

        // The border is heavy next to a change, and only the half towards the
        // deleted lines if there is nothing else left of it
        let mark = line.and_then(|_| state.change_marks.get(line_idx));
        let (border, border_color) = match mark {
            None => ("│", theme.border),
            Some(Mark::Changed) => ("┃", theme.change_marker),
            Some(Mark::DeletedAbove) => ("╿", theme.change_marker),
            Some(Mark::DeletedBelow) => ("╽", theme.change_marker),
        };

        queue!(
            stdout,
            SetBackgroundColor(theme.bg),
            SetForegroundColor(border_color),
            Print(border),
            SetForegroundColor(theme.position),
            Print(more_left),
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(theme.bg),
        )?;

        let mut drew_inline_image = false;
        // Clamp to current slide: lines past slide_end render as blank.
        if let Some(line) = line {
            // Render image pixels inline (Kitty / iTerm2).
            // Suppressed when an overlay is active to prevent images bleeding through.
            if !suppress_images
                && let LineMeta::Image {
                    ref url,
                    row: image_row,
                    ..
                } = line.meta
                && state.image_cache.is_ready_to_render(url)
            {
                drew_inline_image = state.image_cache.render_image_row(
                    stdout,
                    url,
                    image_row,
                    content_width,
                    theme.bg,
                )?;
                state.images_on_screen |= drew_inline_image;
            }

            // Render placeholder for images not yet ready (loading or pre-rendering)
            if !drew_inline_image
                && let LineMeta::Image {
                    ref url,
                    ref alt,
                    row: image_row,
                    ..
                } = line.meta
                && !state.image_cache.is_ready_to_render(url)
            {
                if image_row == 0 {
                    let label_text = if alt.is_empty() {
                        url.as_str()
                    } else {
                        alt.as_str()
                    };
                    let prefix = "[ Loading: ";
                    let suffix = " ]";
                    let max_inner = content_width.saturating_sub(prefix.len() + suffix.len());
                    let truncated: String = label_text.chars().take(max_inner).collect();
                    let label = format!("{prefix}{truncated}{suffix}");
                    let label_len = label.chars().count();
                    let pad = content_width.saturating_sub(label_len) / 2;
                    queue!(
                        stdout,
                        SetForegroundColor(theme.image_fg),
                        SetAttribute(Attribute::Dim),
                        Print(" ".repeat(pad)),
                        Print(&label),
                        Print(" ".repeat(content_width.saturating_sub(pad + label_len))),
                        SetAttribute(Attribute::Reset),
                        SetBackgroundColor(theme.bg),
                    )?;
                } else {
                    queue!(
                        stdout,
                        SetBackgroundColor(theme.bg),
                        Print(" ".repeat(content_width)),
                        SetAttribute(Attribute::Reset),
                    )?;
                }
                drew_inline_image = true;
            }

            if !drew_inline_image {
                // JSON cursor highlight (skip in diagram mode — cards handle their own highlight)
                let is_json_cursor = state
                    .json_view
                    .as_ref()
                    .and_then(|jv| {
                        if jv.diagram_mode {
                            return None;
                        }
                        jv.cursor_line()
                    })
                    .is_some_and(|cl| cl == line_idx);
                let line_bg = if is_json_cursor {
                    theme.overlay_selected_bg
                } else {
                    theme.bg
                };
                if is_json_cursor {
                    queue!(stdout, SetBackgroundColor(line_bg))?;
                }

                let highlights = if !state.slide_mode {
                    state.search.highlights_for_line(line_idx)
                } else {
                    vec![]
                };
                let mut styled: Option<Vec<StyledSpan>> = if highlights.is_empty() {
                    None
                } else {
                    Some(apply_search_highlights(&line.spans, &highlights, theme))
                };
                // Selection paints over search highlighting, not under it.
                if let Some(range) = state.selection_range_for_line(line_idx) {
                    let base = styled.take();
                    let base_spans = base.as_deref().unwrap_or(&line.spans);
                    styled = Some(apply_selection_highlight(base_spans, range, theme));
                }
                if h_overflow > 0 {
                    let spans = styled.as_deref().unwrap_or(&line.spans);
                    styled = Some(slice_columns(spans, h_shift, content_width));
                }
                let spans: &[StyledSpan] = styled.as_deref().unwrap_or(&line.spans);

                let mut col = 0;
                for span in spans {
                    let expanded;
                    let span = if span.text.contains('\t') {
                        expanded = StyledSpan {
                            text: expand_tabs(&span.text, ViewerState::GUTTER_COLS + col),
                            style: span.style.clone(),
                        };
                        &expanded
                    } else {
                        span
                    };
                    write_span(stdout, span, Some(line_bg))?;
                    col += UnicodeWidthStr::width(span.text.as_str());
                }
                if col < content_width {
                    let fill_bg = if state.selection_fills_line(line_idx) {
                        // Selection continues onto a later line, so carry the
                        // highlight to the right edge rather than leaving a
                        // ragged boundary mid-block.
                        Some(theme.selection_bg)
                    } else if is_json_cursor {
                        Some(line_bg)
                    } else {
                        code_fill_bg(line, theme)
                    };
                    if let Some(bg) = fill_bg {
                        queue!(
                            stdout,
                            SetBackgroundColor(bg),
                            Print(" ".repeat(content_width - col)),
                            SetAttribute(Attribute::Reset),
                            SetBackgroundColor(theme.bg),
                        )?;
                    } else {
                        queue!(stdout, Print(" ".repeat(content_width - col)))?;
                    }
                }
                if is_json_cursor {
                    queue!(stdout, SetBackgroundColor(theme.bg))?;
                }
            }
        } else {
            queue!(stdout, Print(" ".repeat(content_width)))?;
        }

        queue!(
            stdout,
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(theme.bg),
        )?;

        queue!(
            stdout,
            SetForegroundColor(theme.position),
            Print(more_right)
        )?;

        // Scrollbar / right border
        if scrollbar.is_some_and(|bar| bar.thumb_contains(row)) {
            queue!(
                stdout,
                SetForegroundColor(theme.scrollbar_thumb),
                Print("┃"),
                SetAttribute(Attribute::Reset),
            )?;
        } else {
            let bar_color = if scrollbar.is_some() {
                theme.scrollbar_track
            } else {
                theme.border
            };
            queue!(
                stdout,
                SetForegroundColor(bar_color),
                Print("│"),
                SetAttribute(Attribute::Reset),
            )?;
        }
    }

    // iTerm2/Sixel/Terminology: overlay images in a second pass (1 escape sequence per image,
    // not per-row, so scrolling stays smooth).
    if !suppress_images
        && matches!(
            state.image_cache.protocol(),
            crate::image::ImageProtocol::Iterm2
                | crate::image::ImageProtocol::Sixel
                | crate::image::ImageProtocol::Terminology
        )
    {
        let mut row = 0;
        while row < viewport {
            let line_idx = slide_start + row;

            if let Some(line) = state.wrapped.get(line_idx).filter(|_| line_idx < slide_end)
                && let LineMeta::Image {
                    ref url,
                    row: image_row,
                    ..
                } = line.meta
                && state.image_cache.is_ready_to_render(url)
            {
                let first_image_row = image_row;
                let first_screen_row = row;
                let url = url.clone();
                let mut count = 1;
                while first_screen_row + count < viewport {
                    let next_idx = slide_start + first_screen_row + count;
                    if let Some(next) = state.wrapped.get(next_idx).filter(|_| next_idx < slide_end)
                    {
                        if let LineMeta::Image { url: ref u2, .. } = next.meta
                            && *u2 == url
                        {
                            count += 1;
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                // +1 for title bar row; GUTTER_COLS is the 0-based content column start
                state.image_cache.render_block_image(
                    stdout,
                    &url,
                    first_image_row,
                    count,
                    content_width,
                    (first_screen_row + 1) as u16,
                    ViewerState::GUTTER_COLS as u16,
                )?;
                row += count;
                continue;
            }
            row += 1;
        }
    }

    // Status bar
    render_status_bar(stdout, state)?;

    // Overlays (rendered on top)
    match state.mode {
        ViewMode::Toc => render_toc_overlay(stdout, state)?,
        ViewMode::LinkPicker => render_link_picker_overlay(stdout, state)?,
        ViewMode::Reminders => render_reminders_overlay(stdout, state)?,
        ViewMode::FuzzyHeading => render_fuzzy_overlay(stdout, state)?,
        ViewMode::FilePicker => {
            let visible = state.file_picker_visible_entries();
            let viewport = state.viewport();
            if let Some(picker) = state.file_picker.as_mut() {
                picker.keep_selection_visible(visible);
                crate::picker_overlay::render(
                    stdout,
                    picker,
                    &state.theme,
                    state.cols as usize,
                    viewport,
                    state.current_file_idx.is_some(),
                )?;
            }
        }
        ViewMode::Help => render_help_overlay(stdout, state)?,
        _ => {}
    }

    // Toast overlay (renders on top of everything, including other overlays)
    if state.toast.is_some() {
        render_toast_overlay(stdout, state)?;
    }

    Ok(())
}

/// Shown in the status bar while something on screen can be scrolled sideways.
const SIDEWAYS_HINT: (&[Action], &str) = (&[Action::ScrollLeft, Action::ScrollRight], "scroll");

fn render_status_bar(stdout: &mut impl Write, state: &ViewerState) -> io::Result<()> {
    let width = state.cols as usize;
    let viewport = state.viewport();
    let theme = &state.theme;

    if state.mode == ViewMode::FilePicker {
        let count_label = state
            .file_picker
            .as_ref()
            .map(|picker| {
                format!(
                    " {}/{} ",
                    picker.match_count(),
                    crate::picker_overlay::total_label(picker)
                )
            })
            .unwrap_or_default();
        let count_len = count_label.chars().count();
        let hint = crate::picker_overlay::hint(state.current_file_idx.is_some());
        let hint_len = hint.chars().count();
        let needed = 4 + hint_len + count_len;
        let (show_hint, fill) = if width > needed {
            (true, width - needed)
        } else {
            (false, width.saturating_sub(4 + count_len))
        };

        queue!(
            stdout,
            MoveTo(0, (viewport + 1) as u16),
            SetBackgroundColor(theme.bg),
            SetForegroundColor(theme.border),
            Print("╰─"),
        )?;
        if show_hint {
            queue!(stdout, SetForegroundColor(theme.help_hint), Print(hint))?;
        }
        queue!(
            stdout,
            SetForegroundColor(theme.border),
            Print("─".repeat(fill)),
            SetForegroundColor(theme.position),
            Print(&count_label),
            SetForegroundColor(theme.border),
            Print("─╯"),
            SetAttribute(Attribute::Reset),
        )?;
        return Ok(());
    }

    if state.slide_mode {
        let num_slides = state.slide_boundaries.len().max(1);
        let slide_label = format!(" Slide {}/{} ", state.current_slide + 1, num_slides);
        let slide_len = slide_label.chars().count();
        let mut items: Vec<(&[Action], &str)> = vec![
            (&[Action::PrevSlide, Action::NextSlide], "navigate"),
            (&[Action::ToggleTheme], "theme"),
        ];
        if state.max_h_offset() > 0 {
            items.insert(0, SIDEWAYS_HINT);
        }
        let hint = state.keys.hint(Context::Slides, &items);
        let hint_len = hint.chars().count();
        let needed = 4 + slide_len + hint_len;
        let (show_hint, fill) = if width > needed {
            (true, width - needed)
        } else {
            (false, width.saturating_sub(4 + slide_len))
        };

        queue!(
            stdout,
            MoveTo(0, (viewport + 1) as u16),
            SetBackgroundColor(theme.bg),
            SetForegroundColor(theme.border),
            Print("╰─"),
        )?;
        if show_hint {
            queue!(stdout, SetForegroundColor(theme.help_hint), Print(&hint))?;
        }
        queue!(
            stdout,
            SetForegroundColor(theme.border),
            Print("─".repeat(fill)),
            SetForegroundColor(theme.slide_indicator),
            Print(&slide_label),
            SetForegroundColor(theme.border),
            Print("─╯"),
            SetAttribute(Attribute::Reset),
        )?;
        return Ok(());
    }

    if state.mode == ViewMode::Search {
        let search_label = format!(" /{}█ ", state.search.input_buf);
        let search_label_len = search_label.chars().count();
        let fill = width.saturating_sub(3 + search_label_len);
        queue!(
            stdout,
            MoveTo(0, (viewport + 1) as u16),
            SetBackgroundColor(theme.bg),
            SetForegroundColor(theme.border),
            Print("╰─"),
            SetForegroundColor(theme.search_prompt),
            Print(&search_label),
            SetForegroundColor(theme.border),
            Print("─".repeat(fill)),
            Print("╯"),
            SetAttribute(Attribute::Reset),
        )?;
        return Ok(());
    }

    if state.search.has_results() {
        let position = format_position(&state.wrapped, state.offset, viewport);
        let pos_label = format!(" {} ", position);
        let pos_label_len = pos_label.chars().count();

        let search_info = if state.search.matches.is_empty() {
            " no match ".to_string()
        } else {
            format!(
                " {}/{} ",
                state.search.current_idx + 1,
                state.search.matches.len()
            )
        };
        let search_info_len = search_info.chars().count();
        let search_info_fg = if state.search.matches.is_empty() {
            theme.search_no_match
        } else {
            theme.search_prompt
        };
        let fill = width.saturating_sub(4 + search_info_len + pos_label_len);

        queue!(
            stdout,
            MoveTo(0, (viewport + 1) as u16),
            SetBackgroundColor(theme.bg),
            SetForegroundColor(theme.border),
            Print("╰─"),
            SetForegroundColor(search_info_fg),
            Print(&search_info),
            SetForegroundColor(theme.border),
            Print("─".repeat(fill)),
            SetForegroundColor(theme.position),
            Print(&pos_label),
            SetForegroundColor(theme.border),
            Print("─╯"),
            SetAttribute(Attribute::Reset),
        )?;
        return Ok(());
    }

    // JSON-specific status bar
    if let Some(ref jv) = state.json_view {
        let breadcrumb = jv.breadcrumb().unwrap_or_default();
        let bc_label = if jv.diagram_mode || breadcrumb.is_empty() {
            String::new()
        } else {
            format!(" {} ", breadcrumb)
        };
        let bc_len = bc_label.chars().count();

        let node_label = if jv.navigable.is_empty() {
            String::new()
        } else {
            format!(" {}/{} ", jv.cursor + 1, jv.navigable.len())
        };
        let node_len = node_label.chars().count();

        const ROWS: &[Action] = &[Action::ScrollDown, Action::ScrollUp];
        const ALL: &[Action] = &[Action::JsonCollapseAll, Action::JsonExpandAll];
        let items: &[(&[Action], &str)] = if jv.diagram_mode {
            &[
                (ROWS, "rows"),
                (&[Action::JsonCollapse, Action::JsonExpand], "parent/child"),
                (&[Action::JsonToggle], "toggle"),
                (ALL, "all"),
                (&[Action::JsonGraph], "card view"),
            ]
        } else {
            &[
                (ROWS, "navigate"),
                (&[Action::JsonToggle], "toggle"),
                (ALL, "collapse/expand all"),
                (&[Action::JsonGraph], "graph view"),
            ]
        };
        let hint = state.keys.hint(Context::Json, items);
        let hint_len = hint.chars().count();
        let needed = 4 + bc_len + node_len + hint_len;
        let (show_hint, fill) = if width > needed {
            (true, width - needed)
        } else if width > 4 + bc_len + node_len {
            (false, width - 4 - bc_len - node_len)
        } else {
            (false, width.saturating_sub(4 + node_len))
        };

        queue!(
            stdout,
            MoveTo(0, (viewport + 1) as u16),
            SetBackgroundColor(theme.bg),
            SetForegroundColor(theme.border),
            Print("╰─"),
        )?;
        if !bc_label.is_empty() && width > 4 + bc_len + node_len {
            queue!(
                stdout,
                SetForegroundColor(theme.json_path),
                Print(&bc_label),
            )?;
        }
        if show_hint {
            queue!(stdout, SetForegroundColor(theme.help_hint), Print(&hint))?;
        }
        queue!(
            stdout,
            SetForegroundColor(theme.border),
            Print("─".repeat(fill)),
        )?;
        if !node_label.is_empty() {
            queue!(
                stdout,
                SetForegroundColor(theme.position),
                Print(&node_label),
            )?;
        }
        queue!(
            stdout,
            SetForegroundColor(theme.border),
            Print("─╯"),
            SetAttribute(Attribute::Reset),
        )?;
        return Ok(());
    }

    // Normal position bar
    let position = format_position(&state.wrapped, state.offset, viewport);
    let pos_label = format!(" {} ", position);
    let pos_len = pos_label.chars().count();

    let pending = state.image_cache.in_flight_count();
    let loading_label = if pending > 0 {
        let noun = if pending == 1 { "image" } else { "images" };
        format!(" loading {pending} {noun} ")
    } else {
        String::new()
    };
    let loading_len = loading_label.chars().count();

    let mut items: Vec<(&[Action], &str)> = vec![
        (&[Action::Search], "search"),
        (&[Action::FilePicker], "files"),
        (&[Action::Toc], "toc"),
        (&[Action::Links], "links"),
        (&[Action::ToggleTheme], "theme"),
        (&[Action::Help], "help"),
    ];
    if state.max_h_offset() > 0 {
        items.insert(0, SIDEWAYS_HINT);
    }
    let hint = state.keys.hint(Context::Normal, &items);
    let hint_len = hint.chars().count();
    let needed = 4 + hint_len + loading_len + pos_len;
    let (show_hint, fill) = if width > needed {
        (true, width - needed)
    } else {
        (false, width.saturating_sub(4 + loading_len + pos_len))
    };

    queue!(
        stdout,
        MoveTo(0, (viewport + 1) as u16),
        SetBackgroundColor(theme.bg),
        SetForegroundColor(theme.border),
        Print("╰─"),
    )?;
    if show_hint {
        queue!(stdout, SetForegroundColor(theme.help_hint), Print(&hint))?;
    }
    queue!(
        stdout,
        SetForegroundColor(theme.border),
        Print("─".repeat(fill)),
    )?;
    if !loading_label.is_empty() {
        queue!(
            stdout,
            SetForegroundColor(theme.image_fg),
            SetAttribute(Attribute::Dim),
            Print(&loading_label),
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(theme.bg),
        )?;
    }
    queue!(
        stdout,
        SetForegroundColor(theme.position),
        Print(&pos_label),
        SetForegroundColor(theme.border),
        Print("─╯"),
        SetAttribute(Attribute::Reset),
    )
}

// ── Overlay rendering ───────────────────────────────────────────────────────

fn render_toast_overlay(stdout: &mut impl Write, state: &ViewerState) -> io::Result<()> {
    let Some((msg, _)) = state.toast.as_ref() else {
        return Ok(());
    };
    let theme = &state.theme;
    let width = state.cols as usize;
    let viewport = state.viewport();

    // Toast needs 3 rows; skip if viewport is too small
    if viewport < 5 {
        return Ok(());
    }

    let label = format!(" \u{2713} {} ", msg); // ✓ prefix
    let label_len = label.chars().count();
    let box_w = label_len + 2; // │ + content + │
    let x_off = width.saturating_sub(box_w) / 2;
    let y_off = ((viewport / 2) + 1).min(viewport.saturating_sub(3) + 1);

    let inner = box_w.saturating_sub(2);

    // Top border
    queue!(
        stdout,
        MoveTo(x_off as u16, y_off as u16),
        SetBackgroundColor(theme.overlay_bg),
        SetForegroundColor(theme.overlay_border),
        Print("╭"),
        Print("─".repeat(inner)),
        Print("╮"),
    )?;

    // Content row
    queue!(
        stdout,
        MoveTo(x_off as u16, (y_off + 1) as u16),
        SetBackgroundColor(theme.overlay_bg),
        SetForegroundColor(theme.overlay_border),
        Print("│"),
        SetForegroundColor(theme.overlay_text),
        Print(&label),
        SetForegroundColor(theme.overlay_border),
        Print("│"),
    )?;

    // Bottom border
    queue!(
        stdout,
        MoveTo(x_off as u16, (y_off + 2) as u16),
        SetBackgroundColor(theme.overlay_bg),
        SetForegroundColor(theme.overlay_border),
        Print("╰"),
        Print("─".repeat(inner)),
        Print("╯"),
        SetAttribute(Attribute::Reset),
    )?;

    Ok(())
}

/// Arrows that show in which directions a list has more entries.
fn scroll_hint(scroll: usize, visible: usize, count: usize) -> &'static str {
    match (scroll > 0, scroll + visible < count) {
        (true, true) => " ▲▼ ",
        (true, false) => " ▲ ",
        (false, true) => " ▼ ",
        (false, false) => "",
    }
}

/// Place and size of a list overlay (contents, links, reminders), and its
/// top and bottom borders. The rows are up to the overlay.
#[derive(Clone, Copy)]
struct ListFrame {
    x_off: usize,
    y_off: usize,
    box_w: usize,
    visible_entries: usize,
}

impl ListFrame {
    fn new(state: &ViewerState, count: usize) -> Self {
        let width = state.cols as usize;
        let box_w = (width * 2 / 3).max(30).min(width.saturating_sub(6));
        let visible_entries = state.list_visible_entries(count);
        let box_h = visible_entries + 2;
        Self {
            x_off: width.saturating_sub(box_w) / 2,
            y_off: state.viewport().saturating_sub(box_h) / 2 + 1,
            box_w,
            visible_entries,
        }
    }

    fn draw_top(&self, stdout: &mut impl Write, theme: &Theme, title: &str) -> io::Result<()> {
        let room = self.box_w.saturating_sub(3);
        let title = crate::picker_overlay::truncate_end(title, room);
        let dashes = room.saturating_sub(title.width());
        queue!(
            stdout,
            MoveTo(self.x_off as u16, self.y_off as u16),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_border),
            Print("╭─"),
            SetForegroundColor(theme.overlay_text),
            Print(&title),
            SetForegroundColor(theme.overlay_border),
            Print(format!("{}╮", "─".repeat(dashes))),
        )
    }

    /// `scroll_hint` goes after the footer, in the color of the text.
    fn draw_bottom(
        &self,
        stdout: &mut impl Write,
        theme: &Theme,
        footer: &str,
        scroll_hint: &str,
    ) -> io::Result<()> {
        let room = self.box_w.saturating_sub(3 + scroll_hint.width());
        let footer = crate::picker_overlay::truncate_end(footer, room);
        let dashes = room.saturating_sub(footer.width());
        queue!(
            stdout,
            MoveTo(
                self.x_off as u16,
                (self.y_off + 1 + self.visible_entries) as u16
            ),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_border),
            Print("╰─"),
            SetForegroundColor(theme.overlay_muted),
            Print(&footer),
            SetForegroundColor(theme.overlay_text),
            Print(scroll_hint),
            SetForegroundColor(theme.overlay_border),
            Print(format!("{}╯", "─".repeat(dashes))),
            SetAttribute(Attribute::Reset),
        )
    }
}

fn render_toc_overlay(stdout: &mut impl Write, state: &ViewerState) -> io::Result<()> {
    let theme = &state.theme;
    let entries = &state.toc_entries;
    let frame = ListFrame::new(state, entries.len());
    let ListFrame {
        x_off,
        y_off,
        box_w,
        visible_entries,
    } = frame;

    let scroll = state.toc_scroll;

    // Title with count
    let title = format!(
        " Table of Contents ({}/{}) ",
        state.toc_selected + 1,
        entries.len()
    );

    frame.draw_top(stdout, theme, &title)?;

    for i in 0..visible_entries {
        let entry_idx = scroll + i;
        queue!(
            stdout,
            MoveTo(x_off as u16, (y_off + 1 + i) as u16),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_border),
            Print("│"),
        )?;

        if let Some(entry) = entries.get(entry_idx) {
            let is_selected = entry_idx == state.toc_selected;
            let level_tag = format!("H{}", entry.level);
            let indent = ((entry.level as usize).saturating_sub(1)) * 2;
            let prefix = " ".repeat(indent + 1);
            let marker = if is_selected { "▸ " } else { "  " };
            let text = &entry.text;
            // Account for level tag: " H1 " = 4 chars
            let tag_len = level_tag.len() + 2; // space + tag + space
            let available = box_w.saturating_sub(3 + indent + 2 + tag_len);
            let display: String = if text.chars().count() > available {
                text.chars()
                    .take(available.saturating_sub(1))
                    .collect::<String>()
                    + "…"
            } else {
                text.clone()
            };
            let content_len =
                prefix.chars().count() + marker.chars().count() + display.chars().count() + tag_len;
            let padding = box_w.saturating_sub(2).saturating_sub(content_len);

            if is_selected {
                queue!(
                    stdout,
                    SetBackgroundColor(theme.overlay_selected_bg),
                    SetForegroundColor(theme.overlay_selected_fg),
                )?;
            } else {
                queue!(
                    stdout,
                    SetBackgroundColor(theme.overlay_bg),
                    SetForegroundColor(theme.overlay_text),
                )?;
            }
            queue!(
                stdout,
                Print(&prefix),
                Print(marker),
                Print(&display),
                Print(" ".repeat(padding)),
            )?;
            // Level tag (muted)
            if is_selected {
                queue!(
                    stdout,
                    SetForegroundColor(theme.overlay_muted),
                    Print(format!(" {} ", level_tag)),
                    SetBackgroundColor(theme.overlay_bg),
                    SetForegroundColor(theme.overlay_border),
                    Print("│"),
                )?;
            } else {
                queue!(
                    stdout,
                    SetForegroundColor(theme.overlay_muted),
                    Print(format!(" {} ", level_tag)),
                    SetForegroundColor(theme.overlay_border),
                    Print("│"),
                )?;
            }
        } else {
            queue!(
                stdout,
                SetBackgroundColor(theme.overlay_bg),
                Print(" ".repeat(box_w.saturating_sub(2))),
                SetForegroundColor(theme.overlay_border),
                Print("│"),
            )?;
        }
    }

    // Scroll indicators
    let scroll_hint = scroll_hint(scroll, visible_entries, entries.len());

    let navigate = state.keys.hint(
        Context::Toc,
        &[(&[Action::ScrollDown, Action::ScrollUp], "navigate")],
    );
    let footer = format!("{navigate}· Enter jump · Esc close ");
    frame.draw_bottom(stdout, theme, &footer, scroll_hint)
}

fn render_reminders_overlay(stdout: &mut impl Write, state: &ViewerState) -> io::Result<()> {
    let theme = &state.theme;
    let entries = &state.reminder_entries;
    let frame = ListFrame::new(state, entries.len());
    let ListFrame {
        x_off,
        y_off,
        box_w,
        visible_entries,
    } = frame;
    let inner = box_w.saturating_sub(2);

    let selected = state.reminder_selected;
    let title = format!(" Reminders ({}/{}) ", selected + 1, entries.len());

    frame.draw_top(stdout, theme, &title)?;

    // The words line up, so that the texts after them start in one column
    let word_w = entries
        .iter()
        .map(|entry| state.labels.word(entry.reminder.label).width() + 1)
        .max()
        .unwrap_or(0);

    for i in 0..visible_entries {
        let entry_idx = state.reminder_scroll + i;
        queue!(
            stdout,
            MoveTo(x_off as u16, (y_off + 1 + i) as u16),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_border),
            Print("│"),
        )?;

        let Some(entry) = entries.get(entry_idx) else {
            queue!(
                stdout,
                Print(" ".repeat(inner)),
                SetForegroundColor(theme.overlay_border),
                Print("│"),
            )?;
            continue;
        };
        let is_selected = entry_idx == selected;
        let (row_bg, row_fg) = if is_selected {
            (theme.overlay_selected_bg, theme.overlay_selected_fg)
        } else {
            (theme.overlay_bg, theme.overlay_text)
        };
        let marker = if is_selected { " ▸ " } else { "   " };
        let (label_fg, label_bg) = state.labels.colors(entry.reminder.label, theme);
        let word = format!("{}:", state.labels.word(entry.reminder.label));
        let word = crate::picker_overlay::truncate_end(&word, inner.saturating_sub(marker.width()));
        let gap = (word_w + 1).saturating_sub(word.width());
        let used = marker.width() + word.width();
        let gap = gap.min(inner.saturating_sub(used));
        let text = crate::picker_overlay::truncate_end(
            &entry.reminder.text,
            inner.saturating_sub(used + gap),
        );
        let padding = inner.saturating_sub(used + gap + text.width());

        queue!(
            stdout,
            SetBackgroundColor(row_bg),
            SetForegroundColor(row_fg),
            Print(marker),
            SetBackgroundColor(label_bg),
            SetForegroundColor(label_fg),
            Print(&word),
            SetBackgroundColor(row_bg),
            SetForegroundColor(row_fg),
            Print(" ".repeat(gap)),
            Print(&text),
            Print(" ".repeat(padding)),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_border),
            Print("│"),
        )?;
    }

    let navigate = state.keys.hint(
        Context::Reminders,
        &[(&[Action::ScrollDown, Action::ScrollUp], "navigate")],
    );
    let footer = format!("{navigate}· Enter jump · Esc close ");
    let scroll_hint = scroll_hint(state.reminder_scroll, visible_entries, entries.len());
    frame.draw_bottom(stdout, theme, &footer, scroll_hint)
}

fn render_link_picker_overlay(stdout: &mut impl Write, state: &ViewerState) -> io::Result<()> {
    let theme = &state.theme;
    let entries = &state.link_entries;
    let frame = ListFrame::new(state, entries.len());
    let ListFrame {
        x_off,
        y_off,
        box_w,
        visible_entries,
    } = frame;

    let scroll = state.link_scroll;

    let title = format!(" Links ({}/{}) ", state.link_selected + 1, entries.len());

    frame.draw_top(stdout, theme, &title)?;

    for i in 0..visible_entries {
        let entry_idx = scroll + i;
        queue!(
            stdout,
            MoveTo(x_off as u16, (y_off + 1 + i) as u16),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_border),
            Print("│"),
        )?;

        if let Some(entry) = entries.get(entry_idx) {
            let is_selected = entry_idx == state.link_selected;
            let marker = if is_selected { " ▸ " } else { "   " };
            let marker_len = 3;
            let available = box_w.saturating_sub(2 + marker_len);
            let has_text = !entry.text.is_empty() && entry.text != entry.url;

            let (text_part, url_part) = if has_text {
                let sep = " → ";
                let sep_len = sep.chars().count();
                let text_len = entry.text.chars().count();
                let url_len = entry.url.chars().count();

                if text_len + sep_len + url_len <= available {
                    (format!("{}{}", entry.text, sep), entry.url.clone())
                } else if text_len + sep_len + 3 <= available {
                    let url_budget = available - text_len - sep_len;
                    let truncated_url: String = entry
                        .url
                        .chars()
                        .take(url_budget.saturating_sub(1))
                        .collect::<String>()
                        + "…";
                    (format!("{}{}", entry.text, sep), truncated_url)
                } else {
                    let truncated: String = entry
                        .text
                        .chars()
                        .take(available.saturating_sub(1))
                        .collect::<String>()
                        + "…";
                    (truncated, String::new())
                }
            } else {
                let url_display: String = if entry.url.chars().count() > available {
                    entry
                        .url
                        .chars()
                        .take(available.saturating_sub(1))
                        .collect::<String>()
                        + "…"
                } else {
                    entry.url.clone()
                };
                (String::new(), url_display)
            };

            let content_len = text_part.chars().count() + url_part.chars().count();
            let padding = box_w.saturating_sub(2 + marker_len + content_len);

            if is_selected {
                queue!(
                    stdout,
                    SetBackgroundColor(theme.overlay_selected_bg),
                    SetForegroundColor(theme.overlay_selected_fg),
                    Print(marker),
                    Print(&text_part),
                    SetForegroundColor(theme.link_url),
                    Print(&url_part),
                    SetForegroundColor(theme.overlay_selected_fg),
                    Print(" ".repeat(padding)),
                    SetForegroundColor(theme.overlay_border),
                    SetBackgroundColor(theme.overlay_bg),
                    Print("│"),
                )?;
            } else {
                queue!(
                    stdout,
                    SetForegroundColor(theme.overlay_text),
                    Print(marker),
                    Print(&text_part),
                    SetForegroundColor(theme.link_url),
                    Print(&url_part),
                    SetForegroundColor(theme.overlay_text),
                    Print(" ".repeat(padding)),
                    SetForegroundColor(theme.overlay_border),
                    Print("│"),
                )?;
            }
        } else {
            let padding = box_w.saturating_sub(2);
            queue!(
                stdout,
                Print(" ".repeat(padding)),
                SetForegroundColor(theme.overlay_border),
                Print("│"),
            )?;
        }
    }

    let navigate = state.keys.hint(
        Context::Links,
        &[(&[Action::ScrollDown, Action::ScrollUp], "navigate")],
    );
    let footer = format!("{navigate}· Enter open · Esc close ");
    frame.draw_bottom(stdout, theme, &footer, "")
}

fn render_fuzzy_overlay(stdout: &mut impl Write, state: &ViewerState) -> io::Result<()> {
    let theme = &state.theme;
    let width = state.cols as usize;
    let viewport = state.viewport();

    let filtered = fuzzy_filter(&state.toc_entries, &state.fuzzy_input);
    let total = filtered.len();

    let box_w = (width * 2 / 3).max(30).min(width.saturating_sub(6));
    let max_entries = viewport.saturating_sub(6).max(1);
    // Show at least 1 row for "no results" message
    let visible = if total == 0 {
        1
    } else {
        total.min(max_entries)
    };
    let box_h = visible + 3; // input row + entries + bottom
    let x_off = (width.saturating_sub(box_w)) / 2;
    let y_off = (viewport.saturating_sub(box_h)) / 2 + 1;

    let scroll = state.fuzzy_scroll;

    // Input row with match count
    let count_label = if state.fuzzy_input.is_empty() {
        format!("{} headings", total)
    } else if total == 0 {
        "no match".to_string()
    } else {
        format!("{}/{} ", state.fuzzy_selected + 1, total)
    };
    let input_display = format!(" > {}█ ", state.fuzzy_input);
    // Truncate input display if it would overflow the box
    let input_display = if input_display.chars().count() > box_w.saturating_sub(6) {
        let max_input_len = box_w.saturating_sub(10); // leave room for borders + count
        let suffix: String = state
            .fuzzy_input
            .chars()
            .rev()
            .take(max_input_len.saturating_sub(5))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!(" > …{}█ ", suffix)
    } else {
        input_display
    };
    let input_len = input_display.chars().count();
    let count_len = count_label.chars().count();
    let top_dashes = box_w.saturating_sub(3 + input_len + count_len + 1);

    queue!(
        stdout,
        MoveTo(x_off as u16, y_off as u16),
        SetBackgroundColor(theme.overlay_bg),
        SetForegroundColor(theme.overlay_border),
        Print("╭─"),
        SetForegroundColor(theme.search_prompt),
        Print(&input_display),
        SetForegroundColor(theme.overlay_border),
        Print("─".repeat(top_dashes)),
        SetForegroundColor(theme.overlay_muted),
        Print(format!(" {}", count_label)),
        SetForegroundColor(theme.overlay_border),
        Print("╮"),
    )?;

    if total == 0 {
        // "No results" row
        let msg = "  No matching headings";
        let msg_len = msg.chars().count();
        let padding = box_w.saturating_sub(2 + msg_len);
        queue!(
            stdout,
            MoveTo(x_off as u16, (y_off + 1) as u16),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_border),
            Print("│"),
            SetForegroundColor(theme.overlay_muted),
            Print(msg),
            Print(" ".repeat(padding)),
            SetForegroundColor(theme.overlay_border),
            Print("│"),
        )?;
    } else {
        for i in 0..visible {
            let entry_idx = scroll + i;
            queue!(
                stdout,
                MoveTo(x_off as u16, (y_off + 1 + i) as u16),
                SetBackgroundColor(theme.overlay_bg),
                SetForegroundColor(theme.overlay_border),
                Print("│"),
            )?;

            if let Some(entry) = filtered.get(entry_idx) {
                let is_selected = entry_idx == state.fuzzy_selected;
                let level_tag = format!("H{}", entry.level);
                let indent = ((entry.level as usize).saturating_sub(1)) * 2;
                let prefix = " ".repeat(indent + 1);
                let marker = if is_selected { "▸ " } else { "  " };
                let tag_len = level_tag.len() + 2;
                let available = box_w.saturating_sub(3 + indent + 2 + tag_len);
                let display: String = if entry.text.chars().count() > available {
                    entry
                        .text
                        .chars()
                        .take(available.saturating_sub(1))
                        .collect::<String>()
                        + "…"
                } else {
                    entry.text.clone()
                };
                let content_len = prefix.chars().count()
                    + marker.chars().count()
                    + display.chars().count()
                    + tag_len;
                let padding = box_w.saturating_sub(2).saturating_sub(content_len);

                if is_selected {
                    queue!(
                        stdout,
                        SetBackgroundColor(theme.overlay_selected_bg),
                        SetForegroundColor(theme.overlay_selected_fg),
                    )?;
                } else {
                    queue!(
                        stdout,
                        SetBackgroundColor(theme.overlay_bg),
                        SetForegroundColor(theme.overlay_text),
                    )?;
                }

                queue!(
                    stdout,
                    Print(&prefix),
                    Print(marker),
                    Print(&display),
                    Print(" ".repeat(padding)),
                )?;
                // Level tag
                if is_selected {
                    queue!(
                        stdout,
                        SetForegroundColor(theme.overlay_muted),
                        Print(format!(" {} ", level_tag)),
                        SetBackgroundColor(theme.overlay_bg),
                        SetForegroundColor(theme.overlay_border),
                        Print("│"),
                    )?;
                } else {
                    queue!(
                        stdout,
                        SetForegroundColor(theme.overlay_muted),
                        Print(format!(" {} ", level_tag)),
                        SetForegroundColor(theme.overlay_border),
                        Print("│"),
                    )?;
                }
            } else {
                queue!(
                    stdout,
                    SetBackgroundColor(theme.overlay_bg),
                    Print(" ".repeat(box_w.saturating_sub(2))),
                    SetForegroundColor(theme.overlay_border),
                    Print("│"),
                )?;
            }
        }
    }

    // Scroll indicators
    let scroll_hint = scroll_hint(scroll, visible, total);

    let footer = " type to filter · ↑↓ select · Enter jump · Esc ";
    let footer_len = footer.chars().count() + scroll_hint.chars().count();
    let bot_dashes = box_w.saturating_sub(3 + footer_len);

    queue!(
        stdout,
        MoveTo(x_off as u16, (y_off + 1 + visible) as u16),
        SetBackgroundColor(theme.overlay_bg),
        SetForegroundColor(theme.overlay_border),
        Print("╰─"),
        SetForegroundColor(theme.overlay_muted),
        Print(footer),
    )?;
    if !scroll_hint.is_empty() {
        queue!(
            stdout,
            SetForegroundColor(theme.overlay_text),
            Print(scroll_hint),
        )?;
    }
    queue!(
        stdout,
        SetForegroundColor(theme.overlay_border),
        Print(format!("{}╯", "─".repeat(bot_dashes))),
        SetAttribute(Attribute::Reset),
    )?;

    Ok(())
}

// ── Help overlay ────────────────────────────────────────────────────────────

/// A section in the help overlay: section title + list of (key, description) pairs.
pub(crate) struct HelpSection {
    pub title: &'static str,
    pub entries: Vec<(String, &'static str)>,
}

/// Returns the help sections data used by the F1 help overlay.
pub(crate) fn help_sections(keys: &KeyMap) -> Vec<HelpSection> {
    let key = |action, desc| (keys.label(action), desc);
    let fixed = |label: &str, desc| (label.to_string(), desc);
    vec![
        HelpSection {
            title: "Navigation",
            entries: vec![
                key(Action::ScrollDown, "Scroll down one line"),
                key(Action::ScrollUp, "Scroll up one line"),
                key(Action::ScrollLeft, "Scroll wide tables and diagrams left"),
                key(Action::ScrollRight, "Scroll wide tables and diagrams right"),
                key(Action::HalfPageDown, "Scroll down half page"),
                key(Action::HalfPageUp, "Scroll up half page"),
                key(Action::PageDown, "Scroll down full page"),
                key(Action::PageUp, "Scroll up full page"),
                key(Action::Top, "Go to top"),
                key(Action::Bottom, "Go to bottom"),
                key(Action::PrevHeading, "Jump to previous heading"),
                key(Action::NextHeading, "Jump to next heading"),
                key(Action::PrevChange, "Jump to previous change"),
                key(Action::NextChange, "Jump to next change"),
                key(Action::NextFile, "Next file"),
                key(Action::PrevFile, "Previous file"),
                key(Action::Back, "Go back (after following a link)"),
            ],
        },
        HelpSection {
            title: "Modes",
            entries: vec![
                key(Action::Search, "Search (regex auto-detected)"),
                key(Action::NextMatch, "Next search match"),
                key(Action::PrevMatch, "Previous search match"),
                key(Action::Toc, "Table of contents"),
                key(Action::Links, "Link picker (open URLs)"),
                key(Action::Reminders, "Reminders (labels such as TODO:)"),
                key(Action::FuzzyHeading, "Fuzzy heading jump"),
                key(Action::FilePicker, "File picker"),
                key(Action::Help, "This help screen"),
            ],
        },
        HelpSection {
            title: "Actions",
            entries: vec![
                fixed("drag", "Select text and copy it"),
                fixed("scrollbar", "Click or drag to scroll"),
                fixed("click", "Copy heading section, list, or code block"),
                key(Action::CopyDocument, "Copy full document to clipboard"),
                key(Action::CopyCode, "Copy nearest code block"),
                key(Action::ToggleTheme, "Toggle dark / light theme"),
                key(Action::ToggleLineNumbers, "Toggle line numbers"),
                key(Action::ClearChanges, "Clear the marks of changes"),
                key(Action::ToggleMouse, "Toggle mouse capture (native select)"),
                key(Action::Redraw, "Redraw the screen"),
            ],
        },
        HelpSection {
            title: "Quit",
            entries: vec![
                key(Action::Quit, "Quit"),
                fixed("Esc", "Clear selection or search / quit"),
                fixed("Ctrl+c", "Quit"),
            ],
        },
        HelpSection {
            title: "About mdterm",
            entries: vec![
                fixed("Version", env!("CARGO_PKG_VERSION")),
                fixed("Project", env!("CARGO_PKG_REPOSITORY")),
                fixed("Issues", concat!(env!("CARGO_PKG_REPOSITORY"), "/issues")),
                fixed("License", env!("CARGO_PKG_LICENSE")),
            ],
        },
    ]
}

/// Total number of content rows in the help overlay (headers + entries + separators).
pub(crate) fn help_total_rows(sections: &[HelpSection]) -> usize {
    sections.iter().map(|s| s.entries.len() + 2).sum::<usize>() - 1
}

/// Compute the help overlay box dimensions.
/// Returns (key_col_width, desc_col_width, box_width, box_height, visible_rows).
pub(crate) fn help_box_dimensions(
    sections: &[HelpSection],
    term_width: usize,
    viewport: usize,
) -> (usize, usize, usize, usize, usize) {
    // Room for the descriptions, however many keys an action is bound to
    const MAX_KEY_COL: usize = 24;
    let key_col = sections
        .iter()
        .flat_map(|s| s.entries.iter().map(|(k, _)| k.chars().count()))
        .max()
        .unwrap_or(0)
        .min(MAX_KEY_COL);
    let desc_col = sections
        .iter()
        .flat_map(|s| s.entries.iter().map(|(_, d)| d.chars().count()))
        .max()
        .unwrap_or(0);
    let inner_w = key_col + desc_col + 3;
    let box_w = (inner_w + 2).max(40).min(term_width.saturating_sub(4));
    let total_rows = help_total_rows(sections);
    let box_h = (total_rows + 2).min(viewport.saturating_sub(2));
    let visible_rows = box_h.saturating_sub(2);
    (key_col, desc_col, box_w, box_h, visible_rows)
}

fn render_help_overlay(stdout: &mut impl Write, state: &ViewerState) -> io::Result<()> {
    let theme = &state.theme;
    let width = state.cols as usize;
    let viewport = state.viewport();

    let sections = help_sections(&state.keys);

    let (key_col, desc_col, box_w, box_h, visible_rows) =
        help_box_dimensions(&sections, width, viewport);

    let x_off = width.saturating_sub(box_w) / 2;
    let y_off = viewport.saturating_sub(box_h) / 2 + 1;

    // Title
    let title = " Keyboard Shortcuts ";
    let title_len = title.chars().count();
    let top_dashes = box_w.saturating_sub(3 + title_len);

    queue!(
        stdout,
        MoveTo(x_off as u16, y_off as u16),
        SetBackgroundColor(theme.overlay_bg),
        SetForegroundColor(theme.overlay_border),
        Print("╭─"),
        SetForegroundColor(theme.overlay_text),
        Print(title),
        SetForegroundColor(theme.overlay_border),
        Print(format!("{}╮", "─".repeat(top_dashes))),
    )?;

    // Build the flat list of rows to render (section headers + entries)
    let mut rows: Vec<(bool, &str, &str)> = Vec::new(); // (is_header, left, right)
    for (i, section) in sections.iter().enumerate() {
        if i > 0 {
            rows.push((false, "", "")); // blank separator
        }
        rows.push((true, section.title, ""));
        for (key, desc) in &section.entries {
            rows.push((false, key, desc));
        }
    }

    let scroll = state.help_scroll;
    let total_rows = rows.len();
    let can_scroll_up = scroll > 0;
    let can_scroll_down = scroll + visible_rows < total_rows;

    for row_i in 0..visible_rows {
        let screen_y = (y_off + 1 + row_i) as u16;
        queue!(
            stdout,
            MoveTo(x_off as u16, screen_y),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_border),
            Print("│"),
        )?;

        let inner = box_w.saturating_sub(2);
        if let Some(&(is_header, left, right)) = rows.get(scroll + row_i) {
            if is_header {
                // Section heading
                let label = format!(" {} ", left);
                let label_len = label.chars().count();
                let pad = inner.saturating_sub(label_len);
                queue!(
                    stdout,
                    SetForegroundColor(theme.overlay_selected_fg),
                    Print(&label),
                    SetForegroundColor(theme.overlay_bg),
                    Print(" ".repeat(pad)),
                )?;
            } else if left.is_empty() {
                // Blank separator
                queue!(
                    stdout,
                    SetBackgroundColor(theme.overlay_bg),
                    Print(" ".repeat(inner)),
                )?;
            } else {
                // Key + description row
                let key_display: String = left.chars().take(key_col).collect();
                let key_pad = key_col.saturating_sub(key_display.chars().count());
                let desc_display: String = right
                    .chars()
                    .take(desc_col.min(inner.saturating_sub(key_col + 3)))
                    .collect();
                let desc_pad = inner.saturating_sub(1 + key_col + 2 + desc_display.chars().count());
                queue!(
                    stdout,
                    SetForegroundColor(theme.overlay_selected_fg),
                    Print(" "),
                    Print(&key_display),
                    Print(" ".repeat(key_pad)),
                    SetForegroundColor(theme.overlay_border),
                    Print("  "),
                    SetForegroundColor(theme.overlay_text),
                    Print(&desc_display),
                    Print(" ".repeat(desc_pad)),
                )?;
            }
        } else {
            queue!(
                stdout,
                SetBackgroundColor(theme.overlay_bg),
                Print(" ".repeat(inner)),
            )?;
        }

        queue!(stdout, SetForegroundColor(theme.overlay_border), Print("│"),)?;
    }

    // Scroll indicators on title/footer lines
    if can_scroll_up {
        let indicator = " ▲ ";
        let ind_len = indicator.chars().count();
        queue!(
            stdout,
            MoveTo((x_off + box_w - 1 - ind_len) as u16, y_off as u16),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_muted),
            Print(indicator),
            SetForegroundColor(theme.overlay_border),
            Print("╮"),
        )?;
    }

    // Footer
    let scroll_hint = if can_scroll_down { " ▼ more " } else { "" };
    let mut close_keys = state
        .keys
        .labels(Context::Help, &[Action::Help, Action::Quit]);
    close_keys.push("Esc".to_string());
    let footer = format!(" {}  close ", close_keys.join(" / "));
    let footer_len = footer.chars().count() + scroll_hint.chars().count();
    let bot_dashes = box_w.saturating_sub(3 + footer_len);
    queue!(
        stdout,
        MoveTo(x_off as u16, (y_off + 1 + visible_rows) as u16),
        SetBackgroundColor(theme.overlay_bg),
        SetForegroundColor(theme.overlay_border),
        Print("╰─"),
        SetForegroundColor(theme.overlay_muted),
        Print(&footer),
    )?;
    if can_scroll_down {
        queue!(
            stdout,
            SetForegroundColor(theme.overlay_muted),
            Print(scroll_hint),
        )?;
    }
    queue!(
        stdout,
        SetForegroundColor(theme.overlay_border),
        Print(format!("{}╯", "─".repeat(bot_dashes))),
        SetAttribute(Attribute::Reset),
    )?;

    Ok(())
}

// ── Helpers ─────────────────────────────────────────────────────────────────

fn format_position(lines: &[Line], offset: usize, viewport: usize) -> String {
    if lines.len() <= viewport {
        "All".to_string()
    } else if offset == 0 {
        "Top".to_string()
    } else if offset >= lines.len().saturating_sub(viewport) {
        "Bot".to_string()
    } else {
        let pct = (offset + viewport) * 100 / lines.len();
        format!("{}%", pct)
    }
}

/// Re-splits `spans` at every boundary in `bounds` and hands each resulting
/// piece to `restyle`, which may adjust its style based on the piece's absolute
/// character offset.
///
/// Total character count is preserved — only the span boundaries move — so
/// character offsets computed against the input stay valid against the output.
/// That is what lets selection highlighting run over already search-highlighted
/// spans without recomputing anything.
fn restyle_ranges(
    spans: &[StyledSpan],
    bounds: &[usize],
    restyle: impl Fn(usize, &mut Style),
) -> Vec<StyledSpan> {
    let mut result = Vec::new();
    let mut char_offset = 0;

    for span in spans {
        let chars: Vec<char> = span.text.chars().collect();
        let span_start = char_offset;
        let span_end = char_offset + chars.len();

        let mut cuts = vec![0usize, chars.len()];
        for &bound in bounds {
            if bound > span_start && bound < span_end {
                cuts.push(bound - span_start);
            }
        }
        cuts.sort();
        cuts.dedup();

        for pair in cuts.windows(2) {
            let (local_start, local_end) = (pair[0], pair[1]);
            if local_start >= local_end {
                continue;
            }
            let mut style = span.style.clone();
            restyle(span_start + local_start, &mut style);
            result.push(StyledSpan {
                text: chars[local_start..local_end].iter().collect(),
                style,
            });
        }

        char_offset = span_end;
    }

    result
}

/// Background to paint from the end of `line` to the right edge, if any.
///
/// Only rows made entirely of code background extend to the edge: diagram rows
/// and the continuations of a wrapped code line. The background of inline code
/// and highlights belongs to their text, even if they are alone on a line.
fn code_fill_bg(line: &Line, theme: &Theme) -> Option<Color> {
    let code_bg = Some(theme.code_bg);
    (!line.spans.is_empty() && line.spans.iter().all(|s| s.style.bg == code_bg))
        .then_some(theme.code_bg)
}

/// Overlays the mouse-selection highlight on already-styled spans.
///
/// Applied *after* search highlighting so an active selection visibly wins over
/// a search match underneath it. Frame spans are left alone because the copy
/// leaves them out.
fn apply_selection_highlight(
    spans: &[StyledSpan],
    range: (usize, usize),
    theme: &Theme,
) -> Vec<StyledSpan> {
    let (sel_start, sel_end) = range;
    restyle_ranges(spans, &[sel_start, sel_end], |pos, style| {
        if !style.decoration && pos >= sel_start && pos < sel_end {
            style.bg = Some(theme.selection_bg);
            style.fg = Some(theme.selection_fg);
        }
    })
}

fn apply_search_highlights(
    spans: &[StyledSpan],
    highlights: &[(usize, usize, bool)],
    theme: &Theme,
) -> Vec<StyledSpan> {
    let bounds: Vec<usize> = highlights
        .iter()
        .flat_map(|&(hs, he, _)| [hs, he])
        .collect();
    restyle_ranges(spans, &bounds, |pos, style| {
        let Some(&(_, _, is_current)) = highlights
            .iter()
            .find(|(hs, he, _)| pos >= *hs && pos < *he)
        else {
            return;
        };
        if is_current {
            style.bg = Some(theme.search_current_bg);
            style.fg = Some(theme.search_current_fg);
            style.bold = true;
        } else {
            style.bg = Some(theme.search_match_bg);
            // The text color of a label only suits the background it just lost
            if style.label.is_some() {
                style.fg = Some(theme.fg);
            }
        }
    })
}

const TAB_STOP: usize = 8;

/// Replaces tabs with spaces up to the next tab stop, for text at column `col` of
/// the frame. The terminal's own stops don't move with a centered frame.
fn expand_tabs(text: &str, col: usize) -> String {
    let mut out = String::with_capacity(text.len() + TAB_STOP);
    for (i, part) in text.split('\t').enumerate() {
        if i > 0 {
            let at = col + UnicodeWidthStr::width(out.as_str());
            out.push_str(&" ".repeat(TAB_STOP - at % TAB_STOP));
        }
        out.push_str(part);
    }
    out
}

fn write_span(
    stdout: &mut impl Write,
    span: &StyledSpan,
    restore_bg: Option<Color>,
) -> io::Result<()> {
    let s = &span.style;

    // OSC 8 hyperlink start
    if let Some(ref url) = s.link_url {
        queue!(stdout, Print(format!("\x1b]8;;{}\x1b\\", url)))?;
    }

    if let Some(fg) = s.fg {
        queue!(stdout, SetForegroundColor(fg))?;
    }
    if let Some(bg) = s.bg {
        queue!(stdout, SetBackgroundColor(bg))?;
    }
    if s.bold {
        queue!(stdout, SetAttribute(Attribute::Bold))?;
    }
    if s.italic {
        queue!(stdout, SetAttribute(Attribute::Italic))?;
    }
    if s.underline {
        queue!(stdout, SetAttribute(Attribute::Underlined))?;
    }
    if s.strikethrough {
        queue!(stdout, SetAttribute(Attribute::CrossedOut))?;
    }
    if s.dim {
        queue!(stdout, SetAttribute(Attribute::Dim))?;
    }

    queue!(stdout, Print(&span.text), SetAttribute(Attribute::Reset))?;

    // OSC 8 hyperlink end
    if s.link_url.is_some() {
        queue!(stdout, Print("\x1b]8;;\x1b\\"))?;
    }

    if let Some(bg) = restore_bg {
        queue!(stdout, SetBackgroundColor(bg))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_sections_non_empty() {
        let sections = help_sections(&KeyMap::default());
        assert!(sections.len() >= 3, "expected at least 3 help sections");
        for section in &sections {
            assert!(!section.title.is_empty());
            assert!(!section.entries.is_empty());
        }
    }

    #[test]
    fn help_sections_no_duplicate_keys() {
        let sections = help_sections(&KeyMap::default());
        let mut seen = std::collections::HashSet::new();
        for section in &sections {
            for (key, _) in &section.entries {
                assert!(
                    seen.insert(key),
                    "duplicate help key: {:?} in section {:?}",
                    key,
                    section.title
                );
            }
        }
    }

    #[test]
    fn help_sections_entries_have_content() {
        let sections = help_sections(&KeyMap::default());
        for section in &sections {
            for (key, desc) in &section.entries {
                assert!(!key.is_empty(), "empty key in section {}", section.title);
                assert!(
                    !desc.is_empty(),
                    "empty desc for key {} in section {}",
                    key,
                    section.title
                );
            }
        }
    }

    // ── is_help_toggle matrix ─────────────────────────────────────────────

    const ALL_MODES: &[ViewMode] = &[
        ViewMode::Normal,
        ViewMode::Search,
        ViewMode::Toc,
        ViewMode::LinkPicker,
        ViewMode::Reminders,
        ViewMode::FuzzyHeading,
        ViewMode::FilePicker,
        ViewMode::Help,
    ];

    fn toggle(code: KeyCode, mods: KeyModifiers, mode: ViewMode) -> bool {
        is_help_toggle(code, mods, mode, false, false)
    }

    #[test]
    fn f1_toggles_from_every_mode() {
        for &m in ALL_MODES {
            assert!(
                toggle(KeyCode::F(1), KeyModifiers::NONE, m),
                "F1 should toggle help from {:?}",
                m
            );
        }
    }

    #[test]
    fn question_mark_toggles_except_text_input() {
        for &m in ALL_MODES {
            let expected = !m.accepts_text_input();
            assert_eq!(
                toggle(KeyCode::Char('?'), KeyModifiers::NONE, m),
                expected,
                "`?` toggle in {:?} should be {}",
                m,
                expected
            );
        }
    }

    #[test]
    fn ctrl_question_mark_never_toggles() {
        for &m in ALL_MODES {
            assert!(
                !toggle(KeyCode::Char('?'), KeyModifiers::CONTROL, m),
                "Ctrl+? must not toggle help (mode {:?})",
                m
            );
        }
    }

    #[test]
    fn h_opens_from_normal_and_closes_from_help_only() {
        for &m in ALL_MODES {
            let expected = matches!(m, ViewMode::Normal | ViewMode::Help);
            for code in [KeyCode::Char('h'), KeyCode::Char('H')] {
                assert_eq!(
                    toggle(code, KeyModifiers::NONE, m),
                    expected,
                    "{:?} in {:?} should be {}",
                    code,
                    m,
                    expected
                );
            }
        }
    }

    #[test]
    fn ctrl_h_never_toggles() {
        for &m in ALL_MODES {
            for code in [KeyCode::Char('h'), KeyCode::Char('H')] {
                assert!(
                    !is_help_toggle(code, KeyModifiers::CONTROL, m, false, false),
                    "Ctrl+{:?} must not toggle help (mode {:?})",
                    code,
                    m
                );
            }
        }
    }

    #[test]
    fn h_yields_to_slide_and_json_nav_but_question_mark_and_f1_do_not() {
        // h/H must not steal focus from slide-mode prev-slide or JSON navigation
        for &(slide, json) in &[(true, false), (false, true), (true, true)] {
            for code in [KeyCode::Char('h'), KeyCode::Char('H')] {
                assert!(
                    !is_help_toggle(code, KeyModifiers::NONE, ViewMode::Normal, slide, json),
                    "h/H must yield when slide={} json_nav={}",
                    slide,
                    json
                );
            }
            // But ? and F1 remain universal escape hatches.
            assert!(is_help_toggle(
                KeyCode::Char('?'),
                KeyModifiers::NONE,
                ViewMode::Normal,
                slide,
                json
            ));
            assert!(is_help_toggle(
                KeyCode::F(1),
                KeyModifiers::NONE,
                ViewMode::Normal,
                slide,
                json
            ));
        }
    }

    #[test]
    fn h_still_closes_help_even_when_slide_or_json_nav_context_remains() {
        // Closing help from Help mode must work regardless of the backdrop state.
        for &(slide, json) in &[(false, false), (true, false), (false, true), (true, true)] {
            for code in [KeyCode::Char('h'), KeyCode::Char('H')] {
                assert!(
                    is_help_toggle(code, KeyModifiers::NONE, ViewMode::Help, slide, json),
                    "h/H must close Help regardless of slide/json context"
                );
            }
        }
    }

    #[test]
    fn unrelated_keys_never_toggle() {
        for &m in ALL_MODES {
            for code in [
                KeyCode::Char('j'),
                KeyCode::Char('k'),
                KeyCode::Char('q'),
                KeyCode::Esc,
                KeyCode::Enter,
                KeyCode::F(2),
            ] {
                assert!(
                    !toggle(code, KeyModifiers::NONE, m),
                    "{:?} must not toggle help (mode {:?})",
                    code,
                    m
                );
            }
        }
    }

    #[test]
    fn help_box_dimensions_reasonable_80x24() {
        let (key_col, desc_col, box_w, box_h, visible_rows) =
            help_box_dimensions(&help_sections(&KeyMap::default()), 80, 24);
        assert!(key_col > 0);
        assert!(desc_col > 0);
        assert!(box_w >= 40, "box_w should be at least 40");
        assert!(box_w <= 80, "box_w should fit terminal");
        assert!(box_h <= 24, "box_h should fit viewport");
        assert!(visible_rows <= box_h);
    }

    #[test]
    fn help_box_dimensions_narrow_terminal() {
        let (_, _, box_w, box_h, _) =
            help_box_dimensions(&help_sections(&KeyMap::default()), 50, 20);
        assert!(
            box_w <= 46,
            "box_w should be constrained by narrow terminal"
        );
        assert!(box_h <= 20);
    }

    #[test]
    fn help_box_dimensions_short_viewport() {
        let (_, _, _, box_h, visible_rows) =
            help_box_dimensions(&help_sections(&KeyMap::default()), 120, 10);
        assert!(box_h <= 8, "box_h should be constrained by short viewport");
        assert!(visible_rows <= box_h);
    }

    #[test]
    fn help_total_rows_matches_sections() {
        let total = help_total_rows(&help_sections(&KeyMap::default()));
        let sections = help_sections(&KeyMap::default());
        let expected: usize = sections.iter().map(|s| s.entries.len() + 2).sum::<usize>() - 1;
        assert_eq!(total, expected);
    }

    #[test]
    fn help_scroll_truncated_viewport() {
        // With a very short viewport, visible_rows < total_rows means scrolling is needed.
        let total = help_total_rows(&help_sections(&KeyMap::default()));
        let (_, _, _, _, visible) = help_box_dimensions(&help_sections(&KeyMap::default()), 80, 10);
        assert!(
            visible < total,
            "short viewport should truncate help: visible={visible}, total={total}"
        );
    }

    #[test]
    fn slug_basic() {
        assert_eq!(heading_to_slug("Hello World"), "hello-world");
    }

    #[test]
    fn slug_punctuation_stripped() {
        assert_eq!(heading_to_slug("Rust 2024!"), "rust-2024");
        assert_eq!(heading_to_slug("What's new?"), "whats-new");
    }

    #[test]
    fn slug_consecutive_hyphens_collapsed() {
        assert_eq!(heading_to_slug("foo--bar"), "foo-bar");
        assert_eq!(heading_to_slug("a  b"), "a-b");
    }

    #[test]
    fn slug_unicode() {
        assert_eq!(heading_to_slug("café"), "café");
        assert_eq!(heading_to_slug("Über"), "über");
    }

    #[test]
    fn slug_multi_char_lowercase() {
        assert_eq!(heading_to_slug("straße"), "straße");
    }

    #[test]
    fn slug_leading_trailing_trimmed() {
        assert_eq!(heading_to_slug(" Hello "), "hello");
        assert_eq!(heading_to_slug("- - -"), "");
        assert_eq!(heading_to_slug("--foo--"), "foo");
    }

    #[test]
    fn slug_mixed_unicode_punctuation() {
        assert_eq!(heading_to_slug("Héllo, World!"), "héllo-world");
    }

    #[test]
    fn slug_empty_and_special_only() {
        assert_eq!(heading_to_slug(""), "");
        assert_eq!(heading_to_slug("!@#$%"), "");
    }

    // ── link_at_position tests ─────────────────────────────────────────────

    /// Build a minimal `ViewerState` with pre-set `wrapped` lines for hit-testing.
    fn make_state_with_lines(lines: Vec<Line>) -> ViewerState {
        let opts = ViewerOptions {
            files: vec![],
            initial_content: String::new(),
            filename: String::new(),
            theme: crate::theme::Theme::dark(),
            alternate_theme: crate::theme::Theme::light(),
            slide_mode: false,
            line_numbers: false,
            labels: LabelSet::default(),
            width_override: None,
            center: false,
            keys: KeyMap::default(),
            picker_root: None,
        };
        let mut state = ViewerState::new(opts, 80, 24);
        state.wrapped = lines;
        state
    }

    fn span(text: &str, link: Option<&str>) -> StyledSpan {
        StyledSpan {
            text: text.to_string(),
            style: crate::style::Style {
                link_url: link.map(String::from),
                ..Default::default()
            },
        }
    }

    fn line(spans: Vec<StyledSpan>) -> Line {
        Line {
            spans,
            meta: LineMeta::None,
            ..Default::default()
        }
    }

    #[test]
    fn link_at_position_hits_link_span() {
        // Line 0: "Hello " (6 cols) + "click me" (8 cols, linked)
        let state = make_state_with_lines(vec![line(vec![
            span("Hello ", None),
            span("click me", Some("https://example.com")),
        ])]);
        // term_row=1 (first content row), gutter is 2 cols
        // "Hello " starts at content_col 0..6, "click me" at 6..14
        assert_eq!(
            state.link_at_position(1, 2 + 6),
            Some("https://example.com")
        );
        assert_eq!(
            state.link_at_position(1, 2 + 13),
            Some("https://example.com")
        );
    }

    #[test]
    fn link_at_position_misses_plain_span() {
        let state = make_state_with_lines(vec![line(vec![
            span("Hello ", None),
            span("click me", Some("https://example.com")),
        ])]);
        // Gutter is 2 cols; click on "Hello " (no link) at content cols 0 and 5.
        assert_eq!(state.link_at_position(1, 2), None);
        assert_eq!(state.link_at_position(1, 2 + 5), None);
    }

    #[test]
    fn link_at_position_returns_none_for_gutter() {
        let state =
            make_state_with_lines(vec![line(vec![span("link", Some("https://example.com"))])]);
        // Column 0 and 1 are the gutter ("│ ")
        assert_eq!(state.link_at_position(1, 0), None);
        assert_eq!(state.link_at_position(1, 1), None);
    }

    #[test]
    fn link_at_position_returns_none_for_title_bar() {
        let state =
            make_state_with_lines(vec![line(vec![span("link", Some("https://example.com"))])]);
        // Row 0 is the title bar
        assert_eq!(state.link_at_position(0, 2), None);
    }

    #[test]
    fn link_at_position_returns_none_past_end_of_line() {
        let state = make_state_with_lines(vec![line(vec![span("short", None)])]);
        // "short" is 5 cols wide; clicking at col 5+ past the content
        assert_eq!(state.link_at_position(1, 2 + 10), None);
    }

    #[test]
    fn link_at_position_returns_none_past_last_line() {
        let state = make_state_with_lines(vec![line(vec![span("only line", None)])]);
        // Row 2 maps to line index 1 which doesn't exist
        assert_eq!(state.link_at_position(2, 2), None);
    }

    #[test]
    fn link_at_position_multiple_links_on_one_line() {
        let state = make_state_with_lines(vec![line(vec![
            span("aa", Some("https://a.com")),
            span(" ", None),
            span("bb", Some("https://b.com")),
        ])]);
        // "aa" at cols 0..2, " " at 2..3, "bb" at 3..5 (offset by 2-col gutter)
        assert_eq!(state.link_at_position(1, 2), Some("https://a.com"));
        assert_eq!(state.link_at_position(1, 2 + 1), Some("https://a.com"));
        assert_eq!(state.link_at_position(1, 2 + 2), None); // space
        assert_eq!(state.link_at_position(1, 2 + 3), Some("https://b.com"));
        assert_eq!(state.link_at_position(1, 2 + 4), Some("https://b.com"));
    }

    // ── Row → line mapping (slide mode) ─────────────────────────────────────

    /// Builds 10 blank content lines with slide boundaries at 0, 5 and 10.
    fn make_slide_state(current_slide: usize) -> ViewerState {
        let mut state = make_state_with_lines((0..10).map(|_| line(vec![])).collect());
        state.slide_mode = true;
        state.slide_boundaries = vec![0, 5, 10];
        state.current_slide = current_slide;
        state
    }

    #[test]
    fn line_idx_at_row_respects_slide_start() {
        // Slide 1 starts at wrapped line 5, so the first content row maps there —
        // not to `offset`, which stays 0 in slide mode.
        let state = make_slide_state(1);
        assert_eq!(state.offset, 0);
        assert_eq!(state.line_idx_at_row(1), Some(5));
        assert_eq!(state.line_idx_at_row(2), Some(6));
    }

    #[test]
    fn line_idx_at_row_stops_at_slide_end() {
        // Slide 0 covers lines 0..5; rows past that must not bleed into slide 1.
        let state = make_slide_state(0);
        assert_eq!(state.line_idx_at_row(5), Some(4));
        assert_eq!(state.line_idx_at_row(6), None);
    }

    #[test]
    fn line_idx_at_row_title_bar_is_none() {
        let state = make_state_with_lines(vec![line(vec![])]);
        assert_eq!(state.line_idx_at_row(0), None);
    }

    #[test]
    fn line_idx_at_row_past_document_end_is_none() {
        let state = make_state_with_lines(vec![line(vec![]), line(vec![])]);
        assert_eq!(state.line_idx_at_row(2), Some(1));
        assert_eq!(state.line_idx_at_row(3), None);
    }

    #[test]
    fn line_idx_at_row_uses_scroll_offset_when_not_in_slide_mode() {
        let mut state = make_state_with_lines((0..10).map(|_| line(vec![])).collect());
        state.offset = 3;
        assert_eq!(state.line_idx_at_row(1), Some(3));
    }

    #[test]
    fn line_idx_at_row_status_bar_is_none() {
        // Content renders at rows 1..=viewport(). The status bar sits one row
        // below that, and with a document taller than the viewport its index is
        // still in range — so only the explicit ceiling rejects it.
        let state = make_state_with_lines((0..40).map(|_| line(vec![])).collect());
        let viewport = state.viewport();
        assert_eq!(state.line_idx_at_row(viewport), Some(viewport - 1));
        assert_eq!(state.line_idx_at_row(viewport + 1), None);
    }

    #[test]
    fn link_at_position_respects_slide_window() {
        // A link on line 5 (start of slide 1) must resolve on slide 1's first row
        // and must not resolve while slide 0 is showing.
        let mut lines: Vec<Line> = (0..10).map(|_| line(vec![])).collect();
        lines[5] = line(vec![span("link", Some("https://slide1.com"))]);
        let mut state = make_state_with_lines(lines);
        state.slide_mode = true;
        state.slide_boundaries = vec![0, 5, 10];

        state.current_slide = 1;
        assert_eq!(state.link_at_position(1, 2), Some("https://slide1.com"));

        // On slide 0, row 6 would have mapped to line 5 before the window clamp.
        state.current_slide = 0;
        assert_eq!(state.link_at_position(6, 2), None);
    }

    // ── Mouse selection ─────────────────────────────────────────────────────

    fn text_line(text: &str) -> Line {
        line(vec![span(text, None)])
    }

    /// A completed (mouse-up) selection spanning `anchor`..`cursor`.
    ///
    /// `anchor_col` is reconstructed as if the press had landed on the anchor
    /// character, which is what the click-dispatch path reads.
    fn finished_selection(anchor: (usize, usize), cursor: (usize, usize)) -> Selection {
        Selection {
            anchor,
            cursor,
            anchor_col: (ViewerState::GUTTER_COLS + anchor.1) as u16,
            dragging: false,
            moved: anchor != cursor,
        }
    }

    /// Drains the test clipboard, returning what `copy_to_clipboard` last stored.
    fn last_copied() -> Option<String> {
        TEST_CLIPBOARD.with(|c| c.borrow_mut().take())
    }

    /// Selects from (start_line, start_col) to (end_line, end_col) and returns
    /// the text that would be copied.
    fn select_text(state: &mut ViewerState, from: (usize, usize), to: (usize, usize)) -> String {
        state.selection = Some(finished_selection(from, to));
        state.selection_text()
    }

    #[test]
    fn selection_starts_collapsed_and_unmoved() {
        let sel = Selection::new((2, 5), 7);
        assert_eq!(sel.anchor, sel.cursor);
        assert!(sel.dragging);
        assert!(!sel.moved, "a press alone is not yet a drag");
    }

    #[test]
    fn drag_threshold_ignores_a_single_cell_but_not_a_row_change() {
        let sel = Selection::new((2, 5), 7);
        assert!(!sel.exceeds_drag_threshold(2, 7));
        assert!(!sel.exceeds_drag_threshold(2, 8));
        assert!(!sel.exceeds_drag_threshold(2, 6));
        assert!(sel.exceeds_drag_threshold(2, 9));
        assert!(sel.exceeds_drag_threshold(2, 5));
        // A row change counts immediately, however small the column move.
        assert!(sel.exceeds_drag_threshold(3, 7));
    }

    #[test]
    fn selection_ordered_normalizes_backwards_drag() {
        let sel = finished_selection((5, 2), (1, 8));
        assert_eq!(sel.ordered(), ((1, 8), (5, 2)));
    }

    #[test]
    fn selection_text_within_one_line() {
        let mut state = make_state_with_lines(vec![text_line("hello world")]);
        // End offset is exclusive: 0..5 is "hello".
        assert_eq!(select_text(&mut state, (0, 0), (0, 5)), "hello");
        assert_eq!(select_text(&mut state, (0, 6), (0, 11)), "world");
    }

    #[test]
    fn selection_text_backwards_drag_matches_forwards() {
        let mut state = make_state_with_lines(vec![text_line("hello world")]);
        let forwards = select_text(&mut state, (0, 0), (0, 5));
        let backwards = select_text(&mut state, (0, 5), (0, 0));
        assert_eq!(forwards, backwards);
    }

    #[test]
    fn selection_text_spans_multiple_lines() {
        let mut state = make_state_with_lines(vec![
            text_line("first"),
            text_line("second"),
            text_line("third"),
        ]);
        // Partial first line, whole middle line, partial last line.
        assert_eq!(select_text(&mut state, (0, 2), (2, 3)), "rst\nsecond\nthi");
    }

    #[test]
    fn selection_text_clamps_offsets_past_end_of_line() {
        let mut state = make_state_with_lines(vec![text_line("ab"), text_line("cd")]);
        // Dragging past end-of-line must not panic or over-slice.
        assert_eq!(select_text(&mut state, (0, 0), (1, 99)), "ab\ncd");
    }

    #[test]
    fn selection_text_empty_when_no_selection() {
        let state = make_state_with_lines(vec![text_line("hello")]);
        assert_eq!(state.selection_text(), "");
    }

    #[test]
    fn selection_text_wide_chars_slice_by_char_not_byte() {
        let mut state = make_state_with_lines(vec![text_line("日本語です")]);
        // Byte-indexing here would panic or produce mojibake.
        assert_eq!(select_text(&mut state, (0, 1), (0, 3)), "本語");
    }

    #[test]
    fn selection_text_skips_image_rows() {
        let mut state = make_state_with_lines(vec![
            text_line("before"),
            Line {
                spans: vec![span("[img placeholder]", None)],
                meta: LineMeta::Image {
                    url: "http://x/y.png".to_string(),
                    alt: "alt".to_string(),
                    row: 0,
                    total_rows: 1,
                },
                ..Default::default()
            },
            text_line("after"),
        ]);
        assert_eq!(select_text(&mut state, (0, 0), (2, 5)), "before\nafter");
    }

    fn scrolling(line_numbers: bool) -> RenderOptions {
        RenderOptions {
            line_numbers,
            overflow: Overflow::Scroll,
            ..Default::default()
        }
    }

    /// Renders real markdown through the real pipeline at `width`.
    ///
    /// Decoration stripping depends on markdown.rs marking its frame spans, so
    /// these fixtures must come from the renderer rather than imitate it — a
    /// hand-built fixture cannot catch the two sides drifting apart.
    fn make_rendered_state(md: &str, width: usize) -> ViewerState {
        let theme = crate::theme::Theme::dark();
        let res = SyntectRes::load();
        let (lines, _) = crate::markdown::render_with(md, width, &theme, &scrolling(false), &res);
        make_state_with_lines(wrap_lines_with(&lines, width, Overflow::Scroll))
    }

    /// Selects the whole document and returns what would be copied.
    fn select_all(state: &mut ViewerState) -> String {
        let last = state.wrapped.len() - 1;
        let len = state.wrapped[last].char_len();
        select_text(state, (0, 0), (last, len))
    }

    #[test]
    fn selection_text_strips_blockquote_prefix() {
        let mut state = make_rendered_state("> quoted\n", 80);
        assert_eq!(select_all(&mut state).trim(), "quoted");
    }

    #[test]
    fn selection_text_keeps_blank_lines_inside_a_blockquote() {
        // The row between quoted paragraphs draws only the bar. It is still a
        // blank line of the document, not a border.
        let mut state = make_rendered_state("> one\n>\n> two\n", 80);
        assert_eq!(select_all(&mut state).trim(), "one\n\ntwo");
    }

    #[test]
    fn selection_text_strips_code_block_frame() {
        let mut state = make_rendered_state("```rust\nlet x = 1;\n```\n", 80);
        assert_eq!(select_all(&mut state).trim(), "let x = 1;");
    }

    #[test]
    fn selection_text_strips_code_block_line_numbers() {
        let theme = crate::theme::Theme::dark();
        let res = SyntectRes::load();
        // line_numbers: true — the numbers are frame, not content.
        let (lines, _) = crate::markdown::render_with(
            "```rust\nlet x = 1;\n```\n",
            80,
            &theme,
            &scrolling(true),
            &res,
        );
        let mut state = make_state_with_lines(wrap_lines_with(&lines, 80, Overflow::Scroll));
        assert_eq!(select_all(&mut state).trim(), "let x = 1;");
    }

    #[test]
    fn selection_text_drops_code_block_border_lines() {
        let mut state = make_rendered_state("```rust\nfn main() {}\n```\n", 80);
        // Top and bottom borders contribute nothing at all, not blank lines.
        assert_eq!(select_all(&mut state).trim(), "fn main() {}");
    }

    #[test]
    fn selection_text_strips_frame_from_wrapped_code_block() {
        // A code line wider than the viewport wraps, and wrap_lines propagates
        // CodeContent only to the first wrapped line. Any rule that keys off
        // LineMeta leaks box-drawing characters into the clipboard on the
        // continuation lines; the per-span decoration flag survives wrapping.
        let code = "let very_long_variable_name = \
                    some_function_call(argument_one, argument_two, argument_three);";
        let mut state = make_rendered_state(&format!("```rust\n{code}\n```\n"), 60);
        assert!(
            state.wrapped.len() > 3,
            "fixture must actually wrap, got {} lines",
            state.wrapped.len()
        );
        let copied = select_all(&mut state);
        for frame in ['│', '─', '╭', '╮', '╰', '╯'] {
            assert!(
                !copied.contains(frame),
                "copied text leaked frame char {frame:?}: {copied:?}"
            );
        }
        // The code itself survives, without the visual line breaks.
        assert_eq!(copied.trim(), code);
    }

    #[test]
    fn selection_text_rejoins_wrapped_lines() {
        // Narrow enough to break both at spaces and inside a long word.
        let prose = "some plain words that wrap, then a_very_long_identifier_here end";
        for (md, expected) in [
            (format!("{prose}\n"), prose.to_string()),
            (format!("> {prose}\n"), prose.to_string()),
            (format!("- {prose}\n"), format!("• {prose}")),
            (format!("- one\n\n  {prose}\n"), format!("• one\n\n{prose}")),
            (
                "```\nlet a = b +  c + d + e + f;\nnext\n```\n".to_string(),
                "let a = b +  c + d + e + f;\nnext".to_string(),
            ),
        ] {
            let mut state = make_rendered_state(&md, 18);
            assert!(state.wrapped.iter().any(|l| l.soft_wrap.is_some()));
            assert_eq!(select_all(&mut state).trim(), expected);
        }
    }

    #[test]
    fn wrapped_link_is_listed_once() {
        for prefix in ["", "- ", "> ", "> - "] {
            let md = format!("{prefix}[some link text that wraps](https://example.com)\n");
            let mut state = make_rendered_state(&md, 20);
            assert!(state.wrapped.iter().any(|l| l.soft_wrap.is_some()));
            state.finalize_layout();
            let texts: Vec<_> = state.link_entries.iter().map(|l| l.text.as_str()).collect();
            assert_eq!(texts, ["some link text that wraps"], "{prefix:?}");
        }
    }

    #[test]
    fn selection_text_never_contains_frame_characters() {
        // Guards against a new box-drawing element that forgets `Style::frame()`.
        let md = "# Title\n\n## Sub\n\npara\n\n> quote\n>\n> more\n\n- item\n- [ ] task\n\n\
                  1. one\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```rust\nlet x = 1;\n\nlet y = 2;\n```\n\n\
                  ```\nplain\n```\n\n$$x^2$$\n";
        for width in [20, 80] {
            let mut state = make_rendered_state(md, width);
            let copied = select_all(&mut state);
            assert!(
                !copied.contains(|c: char| ('\u{2500}'..='\u{257f}').contains(&c)),
                "frame leaked at width {width}: {copied:?}"
            );
        }
    }

    #[test]
    fn selection_text_strips_json_borders() {
        let theme = crate::theme::Theme::dark();
        let src =
            r#"{"n": 1, "rows": [{"a": "xxx", "b": "yyy"}, {"a": "p", "b": "q"}], "o": {"k": 2}}"#;
        let value: serde_json::Value = serde_json::from_str(src).unwrap();
        let expanded = ["rows", "o"].map(String::from).into();
        let (plain, _) = crate::json::render(src, 80, &theme).unwrap();
        let cards = crate::json::render_interactive(&value, 80, &theme, &expanded).0;
        for lines in [plain, cards] {
            let mut state = make_state_with_lines(wrap_lines_with(&lines, 80, Overflow::Scroll));
            let copied = select_all(&mut state);
            assert!(
                !copied.contains(|c: char| ('\u{2500}'..='\u{257f}').contains(&c)),
                "frame leaked: {copied}"
            );
            assert!(!copied.contains("xxxyyy"), "cells ran together: {copied}");
        }
    }

    #[test]
    fn selection_highlight_leaves_frame_unpainted() {
        let theme = crate::theme::Theme::dark();
        let mut state = make_rendered_state("```rust\nlet x = 1;\n```\n", 80);
        let last = state.wrapped.len() - 1;
        state.selection = Some(finished_selection((0, 0), (last, 0)));
        let row = state
            .wrapped
            .iter()
            .position(ViewerState::contributes_to_copy)
            .unwrap();
        let range = state.selection_range_for_line(row).unwrap();
        for span in apply_selection_highlight(&state.wrapped[row].spans, range, &theme) {
            assert_eq!(
                span.style.bg == Some(theme.selection_bg),
                !span.style.decoration && !span.text.is_empty(),
                "{span:?}"
            );
        }
        // The fill would start to the right of the closing border.
        assert!(!state.selection_fills_line(row));
    }

    #[test]
    fn blockquote_does_not_end_with_an_empty_bar_row() {
        let state = make_rendered_state("> one\n>\n> two\n\nafter\n", 80);
        let bars = state
            .wrapped
            .iter()
            .filter(|l| l.spans.first().is_some_and(|s| s.text.contains('┃')))
            .count();
        assert_eq!(bars, 3, "two paragraphs and the blank row between them");
    }

    #[test]
    fn selection_text_keeps_blank_lines_inside_a_code_block() {
        // A blank code line renders no highlighted spans of its own, so without
        // an explicit content marker the row is built entirely from frame spans
        // — indistinguishable from a border, and silently dropped from the copy.
        let mut state = make_rendered_state("```rust\nlet a = 1;\n\nlet b = 2;\n```\n", 80);
        assert_eq!(select_all(&mut state).trim(), "let a = 1;\n\nlet b = 2;");
    }

    #[test]
    fn selection_text_keeps_blank_lines_in_a_wrapping_code_block() {
        // Same case, but wide enough that every row goes through `word_wrap`.
        // The zero-width content marker has to survive wrapping, which drops
        // empty spans unless told otherwise.
        let long = "x".repeat(100);
        let mut state = make_rendered_state(&format!("```rust\nlet a = 1;\n\n{long}\n```\n"), 60);
        let copied = select_all(&mut state);
        assert!(
            copied.starts_with("let a = 1;\n\n"),
            "blank line lost once the block wraps: {copied:?}"
        );
    }

    #[test]
    fn selection_text_keeps_blank_lines_in_an_unhighlighted_code_block() {
        // No language means no syntax definition, so this takes the other arm of
        // the code-line renderer.
        let mut state = make_rendered_state("```\nalpha\n\nbeta\n```\n", 80);
        assert_eq!(select_all(&mut state).trim(), "alpha\n\nbeta");
    }

    #[test]
    fn selection_text_strips_table_frame() {
        let mut state = make_rendered_state("| a | b |\n|---|---|\n| 1 | 2 |\n", 80);
        let copied = select_all(&mut state);
        for frame in ['│', '─', '╭', '╮', '╰', '╯', '┬', '┴', '├', '┤', '┼'] {
            assert!(
                !copied.contains(frame),
                "copied table leaked frame char {frame:?}: {copied:?}"
            );
        }
        // Cell padding is content, not frame: the columns stay aligned rather
        // than collapsing into "ab".
        let rows: Vec<&str> = copied
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim_end())
            .collect();
        assert_eq!(rows, vec![" a    b", " 1    2"]);
    }

    #[test]
    fn selection_text_strips_invented_heading_separator() {
        // The rule drawn above an H1 has no counterpart in the source.
        let mut state = make_rendered_state("# Title\n\nbody\n", 80);
        let copied = select_all(&mut state);
        assert!(
            !copied.contains('─'),
            "heading separator leaked into the copy: {copied:?}"
        );
    }

    #[test]
    fn selection_text_keeps_a_real_horizontal_rule() {
        // `---` in the source *is* content, unlike the separator above.
        let mut state = make_rendered_state("a\n\n---\n\nb\n", 80);
        assert!(
            select_all(&mut state).contains('─'),
            "an explicit rule is document content and must survive the copy"
        );
    }

    #[test]
    fn selection_fills_line_skips_pure_frame_rows() {
        // A code block's border row contributes nothing to the copy, so its
        // trailing fill must not be painted as if it did.
        let mut state = make_rendered_state("```rust\nlet x = 1;\n```\n", 80);
        let last = state.wrapped.len() - 1;
        state.selection = Some(finished_selection((0, 0), (last, 0)));
        let border = state
            .wrapped
            .iter()
            .position(ViewerState::is_all_decoration)
            .expect("a rendered code block has at least one all-frame row");
        assert!(border < last, "fixture must have a frame row mid-selection");
        assert!(!state.selection_fills_line(border));
    }

    #[test]
    fn selection_highlight_skips_image_rows_it_will_not_copy() {
        // `selection_text` skips image rows, so the highlight must skip them
        // too — otherwise the row reads as selected while a paste omits it.
        let mut state = make_state_with_lines(vec![
            text_line("before"),
            Line {
                spans: vec![span("[img placeholder]", None)],
                meta: LineMeta::Image {
                    url: "http://x/y.png".to_string(),
                    alt: "alt".to_string(),
                    row: 0,
                    total_rows: 1,
                },
                ..Default::default()
            },
            text_line("after"),
        ]);
        state.selection = Some(finished_selection((0, 0), (2, 5)));
        assert_eq!(state.selection_range_for_line(1), None);
        assert!(!state.selection_fills_line(1));
        // The surrounding text rows are still highlighted normally.
        assert!(state.selection_range_for_line(0).is_some());
        assert!(state.selection_fills_line(0));
    }

    #[test]
    fn selection_text_keeps_blank_lines_between_paragraphs() {
        // An empty document line must still produce a newline; only all-frame
        // lines are dropped.
        let mut state =
            make_state_with_lines(vec![text_line("one"), line(vec![]), text_line("two")]);
        assert_eq!(select_text(&mut state, (0, 0), (2, 3)), "one\n\ntwo");
    }

    #[test]
    fn selection_range_for_line_covers_middle_lines_fully() {
        let mut state = make_state_with_lines(vec![
            text_line("aaaa"),
            text_line("bbbb"),
            text_line("cccc"),
        ]);
        state.selection = Some(finished_selection((0, 2), (2, 1)));
        assert_eq!(state.selection_range_for_line(0), Some((2, 4)));
        assert_eq!(state.selection_range_for_line(1), Some((0, 4)));
        assert_eq!(state.selection_range_for_line(2), Some((0, 1)));
    }

    #[test]
    fn selection_range_for_line_none_outside_selection() {
        let mut state = make_state_with_lines(vec![text_line("aaaa"), text_line("bbbb")]);
        state.selection = Some(finished_selection((1, 0), (1, 2)));
        assert_eq!(state.selection_range_for_line(0), None);
        assert_eq!(state.selection_range_for_line(1), Some((0, 2)));
    }

    #[test]
    fn selection_fills_line_only_for_non_final_lines() {
        let mut state = make_state_with_lines(vec![
            text_line("aaaa"),
            text_line("bbbb"),
            text_line("cccc"),
        ]);
        state.selection = Some(finished_selection((0, 1), (2, 2)));
        assert!(state.selection_fills_line(0));
        assert!(state.selection_fills_line(1));
        // The last line ends mid-way, so its fill must not be highlighted.
        assert!(!state.selection_fills_line(2));
    }

    #[test]
    fn selection_pos_at_maps_column_past_gutter() {
        let state = make_state_with_lines(vec![text_line("hello")]);
        assert_eq!(state.selection_pos_at(1, 2), Some((0, 0)));
        assert_eq!(state.selection_pos_at(1, 2 + 3), Some((0, 3)));
        // Chrome rows start no selection.
        assert_eq!(state.selection_pos_at(0, 2), None);
        assert_eq!(state.selection_pos_at(9, 2), None);
    }

    #[test]
    fn selection_pos_clamped_pins_to_last_line() {
        let state = make_state_with_lines(vec![text_line("ab"), text_line("cd")]);
        // Row 9 is past the document; dragging there clamps to the last line.
        assert_eq!(state.selection_pos_clamped(9, 2), Some((1, 0)));
        // Row 0 is the title bar; dragging up clamps to the first visible line.
        assert_eq!(state.selection_pos_clamped(0, 2), Some((0, 0)));
    }

    #[test]
    fn selection_pos_clamped_stops_at_the_last_visible_row() {
        // The status bar is one row below the content. Dragging onto it must not
        // select the line that is still scrolled off screen.
        let state = make_long_state();
        let viewport = state.viewport();
        assert_eq!(
            state.selection_pos_clamped(viewport + 1, 2),
            Some((viewport - 1, 0))
        );
    }

    #[test]
    fn selection_pos_clamped_none_for_empty_document() {
        let state = make_state_with_lines(vec![]);
        assert_eq!(state.selection_pos_clamped(1, 2), None);
    }

    #[test]
    fn apply_selection_highlight_restyles_only_selected_range() {
        let theme = crate::theme::Theme::dark();
        let spans = vec![span("hello world", None)];
        let out = apply_selection_highlight(&spans, (0, 5), &theme);
        let rendered: String = out.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(rendered, "hello world");
        // "hello" is highlighted, " world" is not.
        assert_eq!(out[0].text, "hello");
        assert_eq!(out[0].style.bg, Some(theme.selection_bg));
        assert_eq!(out[1].text, " world");
        assert_eq!(out[1].style.bg, None);
    }

    #[test]
    fn apply_selection_highlight_preserves_text_across_span_boundaries() {
        let theme = crate::theme::Theme::dark();
        let spans = vec![span("abc", None), span("def", None)];
        let out = apply_selection_highlight(&spans, (2, 4), &theme);
        let rendered: String = out.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(rendered, "abcdef");
        // Exactly chars 2 and 3 ("c" and "d") are highlighted.
        let highlighted: String = out
            .iter()
            .filter(|s| s.style.bg == Some(theme.selection_bg))
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(highlighted, "cd");
    }

    #[test]
    fn labels_stay_readable_under_search_and_selection() {
        use crate::theme::{Theme, contrast};

        for theme in [Theme::dark(), Theme::light()] {
            let (lines, _) =
                crate::markdown::render("TODO: a", 80, &theme, &RenderOptions::default());
            let spans = &lines
                .iter()
                .find(|line| line.spans.iter().any(|s| s.style.label.is_some()))
                .unwrap()
                .spans;
            // Only "TODO" matches, so the colon keeps the colors of the label
            let matched = apply_search_highlights(spans, &[(0, 4, false)], &theme);
            assert_eq!(matched[0].text, "TODO");
            assert_eq!(matched[0].style.bg, Some(theme.search_match_bg));
            assert_eq!(matched[1].text, ":");
            assert_eq!(matched[1].style.bg, Some(theme.label_todo_bg));

            let current = apply_search_highlights(spans, &[(0, 4, true)], &theme);
            let selected = apply_selection_highlight(&matched, (0, 4), &theme);
            assert_eq!(selected[0].style.bg, Some(theme.selection_bg));
            for span in [&matched[0], &matched[1], &current[0], &selected[0]] {
                let (fg, bg) = (span.style.fg.unwrap(), span.style.bg.unwrap());
                let ratio = contrast(fg, bg);
                assert!(ratio >= 4.5, "{fg:?} on {bg:?}: {ratio:.2}");
            }
        }
    }

    // ── Mouse event wiring (click vs. drag) ─────────────────────────────────

    fn mouse(kind: MouseEventKind, row: u16, column: u16) -> Event {
        Event::Mouse(crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::empty(),
        })
    }

    fn mouse_down(row: u16, column: u16) -> Event {
        mouse(MouseEventKind::Down(MouseButton::Left), row, column)
    }

    fn drag_to(row: u16, column: u16) -> Event {
        mouse(MouseEventKind::Drag(MouseButton::Left), row, column)
    }

    fn mouse_up(row: u16, column: u16) -> Event {
        mouse(MouseEventKind::Up(MouseButton::Left), row, column)
    }

    /// State holding one task-item line whose `[ ]` sits at byte offset 2 of
    /// `content`, with an empty file path so toggling mutates `content` only.
    fn make_task_state() -> ViewerState {
        let mut state = make_state_with_lines(vec![Line {
            spans: vec![span("☐ do the thing", None)],
            meta: LineMeta::TaskItem {
                list_id: 0,
                checked: false,
                bracket_offset: 2,
            },
            ..Default::default()
        }]);
        state.content = "- [ ] do the thing".to_string();
        state.files = vec![String::new()];
        state
    }

    #[test]
    fn mouse_down_starts_an_empty_selection() {
        let mut state = make_state_with_lines(vec![text_line("hello world")]);
        handle_event(&mut state, mouse_down(1, 2));
        let sel = state
            .selection
            .expect("mouse-down should start a selection");
        assert_eq!(sel.anchor, (0, 0));
        assert_eq!(sel.cursor, sel.anchor, "a press alone selects nothing");
        assert_eq!(
            sel.anchor_col, 2,
            "the press column is kept for click replay"
        );
        assert!(sel.dragging);
        assert!(!sel.moved);
    }

    #[test]
    fn mouse_down_on_chrome_starts_no_selection() {
        let mut state = make_state_with_lines(vec![text_line("hello")]);
        handle_event(&mut state, mouse_down(0, 2)); // row 0 is the title bar
        assert!(state.selection.is_none());
    }

    #[test]
    fn mouse_drag_extends_the_selection() {
        let mut state = make_state_with_lines(vec![text_line("hello world")]);
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(1, 2 + 5));
        let sel = state.selection.expect("selection should survive the drag");
        assert_eq!(sel.anchor, (0, 0));
        assert_eq!(sel.cursor, (0, 5));
        assert!(sel.moved);
        assert_eq!(state.selection_text(), "hello");
    }

    #[test]
    fn click_leaves_no_selection_behind() {
        // A plain line has no copyable metadata, so the click path is a no-op —
        // which keeps this test free of clipboard side effects.
        let mut state = make_state_with_lines(vec![text_line("hello world")]);
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, mouse_up(1, 2));
        assert!(state.selection.is_none());
    }

    #[test]
    fn click_on_task_item_still_toggles_it() {
        // Guards the press-to-release move: the click action must survive it.
        let mut state = make_task_state();
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, mouse_up(1, 2));
        assert_eq!(state.content, "- [x] do the thing");
    }

    #[test]
    fn press_and_release_on_different_rows_is_a_drag_not_a_click() {
        // The task line is row 1; releasing on row 2 means a drag happened, so
        // the checkbox must not toggle.
        let mut state = make_task_state();
        state.wrapped.push(text_line("second line"));
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(2, 2 + 3));
        let sel = state.selection.expect("drag should hold a selection");
        assert!(
            sel.moved,
            "a cross-row drag must latch `moved` so the release handler copies \
             instead of toggling"
        );
        assert_eq!(state.content, "- [ ] do the thing", "drag must not toggle");
    }

    #[test]
    fn drag_over_task_item_copies_and_does_not_toggle() {
        let mut state = make_task_state();
        state.wrapped.push(text_line("second line"));
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(2, 2 + 3));
        handle_event(&mut state, mouse_up(2, 2 + 3));
        assert_eq!(
            state.content, "- [ ] do the thing",
            "dragging across a task item must never toggle its checkbox"
        );
        assert!(
            state.selection.is_some(),
            "selection stays visible after copy as confirmation"
        );
        assert_eq!(
            last_copied().as_deref(),
            Some("☐ do the thing\nsec"),
            "the drag copies the swept range"
        );
    }

    // ── Click vs. drag: threshold and staleness ─────────────────────────────

    #[test]
    fn one_cell_of_jitter_is_still_a_click() {
        // Mouse reporting is cell-granular, so a shaky click on a code block
        // used to copy a single character instead of running the click action.
        let mut state = make_task_state();
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(1, 3));
        let sel = state
            .selection
            .expect("selection survives sub-threshold drag");
        assert!(!sel.moved, "one cell must not count as a drag");
        assert_eq!(
            sel.cursor, sel.anchor,
            "the cursor stays pinned, so no stray one-cell highlight is painted"
        );
        handle_event(&mut state, mouse_up(1, 3));
        assert_eq!(
            state.content, "- [x] do the thing",
            "a jittery click must still toggle"
        );
    }

    #[test]
    fn two_cells_of_travel_is_a_drag() {
        let mut state = make_task_state();
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(1, 4));
        let sel = state.selection.expect("selection should exist");
        assert!(sel.moved, "clearing a full cell counts as a drag");
        assert_eq!(sel.cursor, (0, 2));
    }

    #[test]
    fn drag_threshold_counts_cells_not_characters() {
        // Two cells of travel is one wide character. Measured in characters it
        // would still be a click, and this click writes the file.
        let mut state = make_task_state();
        state.wrapped[0].spans = vec![span("日本語", None)];
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(1, 4));
        handle_event(&mut state, mouse_up(1, 4));
        assert_eq!(state.content, "- [ ] do the thing");
        assert_eq!(last_copied().as_deref(), Some("日"));
    }

    #[test]
    fn drag_returning_to_the_anchor_does_not_dispatch_a_click() {
        // `moved` latches, so a wandering drag cannot decay back into a click
        // that would toggle the checkbox and write the file.
        let mut state = make_task_state();
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(1, 2 + 6));
        handle_event(&mut state, drag_to(1, 2));
        handle_event(&mut state, mouse_up(1, 2));
        assert_eq!(
            state.content, "- [ ] do the thing",
            "a drag that ends where it started is still a drag"
        );
        assert!(
            state.selection.is_none(),
            "an empty drag drops the highlight rather than implying a copy"
        );
    }

    #[test]
    fn click_dispatches_against_the_press_line_not_the_release_row() {
        // Wheel-scrolling between press and release moves the document under a
        // stationary pointer. Dispatching from the release row would toggle a
        // checkbox on a line the user never clicked — and write it to disk.
        let mut state = make_task_state();
        for i in 0..40 {
            state.wrapped.push(text_line(&format!("filler {i}")));
        }
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, mouse(MouseEventKind::ScrollDown, 1, 2));
        assert_eq!(state.offset, 3, "the wheel scrolled the document");
        assert_eq!(
            state.line_idx_at_row(1),
            Some(3),
            "row 1 now resolves to a different line than the press did"
        );
        handle_event(&mut state, mouse_up(1, 2));
        assert_eq!(
            state.content, "- [x] do the thing",
            "the click lands on the pressed line, not whatever scrolled under it"
        );
    }

    #[test]
    fn click_in_the_gutter_does_not_open_a_link() {
        // The gutter rule is part of the click dispatch, so it has to survive
        // being replayed from the anchor rather than the release event.
        let state = make_state_with_lines(vec![line(vec![span("go", Some("https://x.com"))])]);
        assert_eq!(state.link_at_line_col(0, 2), Some("https://x.com"));
        assert_eq!(state.link_at_line_col(0, 1), None);
        assert_eq!(state.link_at_line_col(0, 0), None);
    }

    // ── Drag autoscroll ─────────────────────────────────────────────────────

    fn make_long_state() -> ViewerState {
        // rows = 24 in the test helper, so viewport() == 22.
        make_state_with_lines((0..40).map(|i| text_line(&format!("line {i}"))).collect())
    }

    // ── Scrollbar mouse input ───────────────────────────────────────────────

    /// 220 lines in 22 rows: a 2-row thumb with 20 rows of travel.
    fn make_scrollbar_state() -> ViewerState {
        make_state_with_lines((0..220).map(|i| text_line(&format!("line {i}"))).collect())
    }

    const BAR_COL: u16 = 79;

    #[test]
    fn scrollbar_offset_round_trips_to_the_same_thumb_row() {
        for viewport in 1..40 {
            for total in viewport + 1..viewport * 12 {
                let bar = Scrollbar::new(total, viewport, 0).unwrap();
                for start in 0..=bar.track_range {
                    let offset = bar.offset_for(start);
                    assert!(offset <= bar.max_offset);
                    let moved = Scrollbar::new(total, viewport, offset).unwrap();
                    assert_eq!(moved.thumb_start, start, "{total} lines in {viewport}");
                }
                if bar.track_range > 0 {
                    assert_eq!(bar.offset_for(bar.track_range), bar.max_offset);
                }
            }
        }
    }

    #[test]
    fn scrollbar_track_click_jumps_and_starts_no_selection() {
        let mut state = make_scrollbar_state();
        handle_event(&mut state, mouse_down(12, BAR_COL));
        assert_eq!(state.scrollbar().unwrap().thumb_start, 10);
        assert!(state.selection.is_none());
        handle_event(&mut state, mouse_up(12, BAR_COL));
        assert!(state.scrollbar_drag.is_none());

        handle_event(&mut state, mouse_down(22, BAR_COL));
        assert_eq!(state.offset, state.max_offset());
        handle_event(&mut state, mouse_up(22, BAR_COL));
        handle_event(&mut state, mouse_down(1, BAR_COL));
        assert_eq!(state.offset, 0);
    }

    #[test]
    fn scrollbar_drag_follows_the_pointer_and_clamps() {
        let mut state = make_scrollbar_state();
        handle_event(&mut state, mouse_down(2, BAR_COL)); // second row of the thumb
        assert_eq!(state.offset, 0, "grabbing the thumb does not scroll");
        // Leaving the column keeps the drag, and selects no text.
        handle_event(&mut state, drag_to(7, 10));
        assert_eq!(state.scrollbar().unwrap().thumb_start, 5);
        assert!(state.selection.is_none());
        handle_event(&mut state, drag_to(23, BAR_COL));
        assert_eq!(state.offset, state.max_offset());
        handle_event(&mut state, drag_to(0, BAR_COL));
        assert_eq!(state.offset, 0);

        handle_event(&mut state, mouse_up(0, BAR_COL));
        handle_event(&mut state, drag_to(12, BAR_COL));
        assert_eq!(state.offset, 0, "the release ends the drag");
    }

    #[test]
    fn scrollbar_drag_within_a_row_keeps_the_offset() {
        let mut state = make_scrollbar_state();
        state.offset = 5; // still drawn on the first thumb row
        handle_event(&mut state, mouse_down(1, BAR_COL));
        handle_event(&mut state, drag_to(1, BAR_COL - 1));
        assert_eq!(state.offset, 5);
        handle_event(&mut state, drag_to(0, BAR_COL));
        assert_eq!(state.offset, 0, "pulling up reaches the top");
    }

    #[test]
    fn scrollbar_ignores_the_mouse_when_not_drawn() {
        let mut short = make_state_with_lines(vec![text_line("hello")]);
        handle_event(&mut short, mouse_down(1, BAR_COL));
        assert!(short.scrollbar_drag.is_none());

        let mut slides = make_scrollbar_state();
        slides.slide_mode = true;
        handle_event(&mut slides, mouse_down(12, BAR_COL));
        assert!(slides.scrollbar_drag.is_none());

        let mut overlay = make_scrollbar_state();
        overlay.set_mode(ViewMode::Toc);
        handle_event(&mut overlay, mouse_down(12, BAR_COL));
        assert_eq!(overlay.offset, 0);
    }

    #[test]
    fn opening_an_overlay_ends_a_scrollbar_drag() {
        let mut state = make_scrollbar_state();
        handle_event(&mut state, mouse_down(1, BAR_COL));
        state.set_mode(ViewMode::Toc);
        handle_event(&mut state, drag_to(12, BAR_COL));
        assert_eq!(state.offset, 0);
    }

    #[test]
    fn drag_at_bottom_edge_arms_downward_autoscroll() {
        let mut state = make_long_state();
        let viewport = state.viewport();
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport as u16 + 1, 2));
        assert_eq!(state.drag_autoscroll, 1);
    }

    #[test]
    fn drag_in_middle_disarms_autoscroll() {
        let mut state = make_long_state();
        let viewport = state.viewport();
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport as u16 + 1, 2));
        handle_event(&mut state, drag_to(5, 2));
        assert_eq!(state.drag_autoscroll, 0);
    }

    #[test]
    fn release_disarms_autoscroll() {
        let mut state = make_long_state();
        let viewport = state.viewport() as u16;
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport + 1, 2));
        assert_eq!(state.drag_autoscroll, 1, "edge drag arms autoscroll");
        handle_event(&mut state, mouse_up(viewport, 2));
        assert_eq!(state.drag_autoscroll, 0);
    }

    #[test]
    fn jittery_click_on_an_edge_row_does_not_autoscroll() {
        // The first and last rows are ordinary content. Holding a click there
        // must not scroll the document out from under the pointer.
        let mut state = make_long_state();
        let viewport = state.viewport() as u16;
        handle_event(&mut state, mouse_down(viewport, 2));
        handle_event(&mut state, drag_to(viewport, 3));
        assert!(!state.step_drag_autoscroll());
        assert_eq!(state.offset, 0);
    }

    #[test]
    fn selecting_within_an_edge_row_does_not_autoscroll() {
        // A real drag this time, on the first and last visible rows of a
        // document that could scroll either way.
        let viewport = make_long_state().viewport() as u16;
        for (row, expected) in [(1, "line"), (viewport, "line")] {
            let mut state = make_long_state();
            state.offset = 10;
            handle_event(&mut state, mouse_down(row, 2));
            handle_event(&mut state, drag_to(row, 6));
            assert_eq!(state.drag_autoscroll, 0);
            assert!(!state.step_drag_autoscroll());
            assert_eq!(state.offset, 10);
            handle_event(&mut state, mouse_up(row, 6));
            assert_eq!(last_copied().as_deref(), Some(expected));
        }
    }

    #[test]
    fn moving_past_the_edge_does_not_postpone_the_next_step() {
        // The event loop steps when `autoscroll_due` passes. Motion that pushed
        // it back would stall the scroll for as long as the pointer moved.
        let mut state = make_long_state();
        let below = state.viewport() as u16 + 1;
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(below, 2));
        let due = state.autoscroll_due;
        handle_event(&mut state, drag_to(below, 5));
        assert_eq!(state.autoscroll_due, due);
        assert!(state.step_drag_autoscroll());
        assert!(state.autoscroll_due > due);
    }

    #[test]
    fn esc_dismisses_the_selection_before_quitting() {
        for slide_mode in [false, true] {
            let mut state = make_long_state();
            state.slide_mode = slide_mode;
            state.selection = Some(finished_selection((0, 0), (1, 2)));
            assert!(!handle_normal(
                &mut state,
                KeyCode::Esc,
                KeyModifiers::empty()
            ));
            assert!(state.selection.is_none());
            assert!(handle_normal(
                &mut state,
                KeyCode::Esc,
                KeyModifiers::empty()
            ));
        }
    }

    #[test]
    fn release_after_a_relayout_does_nothing() {
        let mut state = make_long_state();
        last_copied();
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(3, 4));
        state.finalize_layout();
        handle_event(&mut state, mouse_up(3, 4));
        assert_eq!(last_copied(), None);
        assert!(state.selection.is_none());
    }

    #[test]
    fn drag_in_slide_mode_copies_from_the_current_slide() {
        let mut state = make_long_state();
        state.slide_mode = true;
        state.slide_boundaries = vec![0, 5, 10];
        state.current_slide = 1;
        handle_event(&mut state, mouse_down(1, 2));
        // Row 9 is past the slide's five lines, so this stops at its last one.
        handle_event(&mut state, drag_to(9, 60));
        handle_event(&mut state, mouse_up(9, 60));
        assert_eq!(
            last_copied().as_deref(),
            Some("line 5\nline 6\nline 7\nline 8\nline 9")
        );
    }

    #[test]
    fn autoscroll_makes_the_gesture_a_drag() {
        // Pressing the top row and pulling into the title bar resolves to the
        // same line, so only the scroll itself can mark this as a drag. Without
        // that, the release would run the click action.
        let mut state = make_long_state();
        state.offset = 10;
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(0, 2));
        assert!(state.step_drag_autoscroll());
        assert_eq!(state.offset, 9);
        assert!(state.selection.unwrap().moved);
        handle_event(&mut state, mouse_up(0, 2));
        assert_eq!(last_copied().as_deref(), Some("line 9\n"));
    }

    #[test]
    fn autoscroll_step_advances_offset_and_extends_selection() {
        let mut state = make_long_state();
        let viewport = state.viewport();
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport as u16 + 1, 2));
        let before = state.selection.unwrap().cursor;
        assert!(state.step_drag_autoscroll());
        assert_eq!(state.offset, 1);
        let after = state.selection.unwrap().cursor;
        assert!(after > before, "autoscroll should extend the selection");
    }

    #[test]
    fn autoscroll_step_stops_at_document_end() {
        let mut state = make_long_state();
        let viewport = state.viewport();
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport as u16 + 1, 2));
        state.offset = state.max_offset();
        assert!(
            !state.step_drag_autoscroll(),
            "must report no movement at the end of the document"
        );
        assert_eq!(state.offset, state.max_offset());
        // Disarming matters as much as not moving: the event loop pins its poll
        // timeout to the autoscroll cadence while this is non-zero, so a
        // mouse-up we never received would spin it forever.
        assert_eq!(
            state.drag_autoscroll, 0,
            "must disarm once there is nothing left to scroll"
        );
    }

    #[test]
    fn autoscroll_step_is_inert_without_an_active_drag() {
        let mut state = make_long_state();
        state.drag_autoscroll = 1;
        // No selection at all.
        assert!(!state.step_drag_autoscroll());
        // A selection whose drag already ended.
        state.selection = Some(finished_selection((0, 0), (1, 0)));
        assert!(!state.step_drag_autoscroll());
        assert_eq!(state.offset, 0);
    }

    #[test]
    fn drag_at_top_edge_arms_upward_autoscroll() {
        let mut state = make_long_state();
        state.offset = 10;
        handle_event(&mut state, mouse_down(5, 2));
        handle_event(&mut state, drag_to(0, 2));
        assert_eq!(state.drag_autoscroll, -1);
        assert!(state.step_drag_autoscroll());
        assert_eq!(state.offset, 9);
    }

    #[test]
    fn autoscroll_step_stops_at_document_start() {
        let mut state = make_long_state();
        state.offset = 1;
        handle_event(&mut state, mouse_down(5, 2));
        handle_event(&mut state, drag_to(0, 2));
        assert!(state.step_drag_autoscroll());
        assert_eq!(state.offset, 0);
        assert!(!state.step_drag_autoscroll());
        assert_eq!(
            state.drag_autoscroll, 0,
            "must disarm at the top as well as the bottom"
        );
    }

    #[test]
    fn mouse_capture_toggle_disarms_autoscroll() {
        // `m` drops mouse capture, so the Up that would normally disarm
        // autoscroll never arrives. Left armed, the event loop would poll at the
        // 40 ms autoscroll cadence for the rest of the session.
        let mut state = make_long_state();
        let viewport = state.viewport() as u16;
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport + 1, 2));
        assert_eq!(state.drag_autoscroll, 1);

        handle_normal(&mut state, KeyCode::Char('m'), KeyModifiers::empty());
        assert!(state.selection.is_none());
        assert!(!state.step_drag_autoscroll());
        assert_eq!(
            state.drag_autoscroll, 0,
            "the step that finds no live drag must disarm, not just decline to scroll"
        );
    }

    #[test]
    fn relayout_during_a_drag_disarms_autoscroll() {
        // Same invariant, reached the other way: an image landing mid-drag
        // clears the selection out from under the autoscroll timer.
        let mut state = make_long_state();
        let viewport = state.viewport() as u16;
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport + 1, 2));
        state.finalize_layout();
        assert!(!state.step_drag_autoscroll());
        assert_eq!(state.drag_autoscroll, 0);
    }

    #[test]
    fn slide_mode_disarms_autoscroll() {
        let mut state = make_long_state();
        let viewport = state.viewport() as u16;
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport + 1, 2));
        state.slide_mode = true;
        assert!(!state.step_drag_autoscroll());
        assert_eq!(state.drag_autoscroll, 0);
        assert_eq!(state.offset, 0, "slide mode owns its own position");
    }

    #[test]
    fn opening_an_overlay_mid_drag_cancels_the_selection() {
        // Down/Drag/Up are all gated on Normal mode, so an overlay opened while
        // the button is held swallows the release. Left alone that strands a
        // `dragging` selection and leaves autoscroll running on its 40 ms timer
        // until it runs out of document.
        let mut state = make_long_state();
        let viewport = state.viewport() as u16;
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport + 1, 2));
        assert_eq!(state.drag_autoscroll, 1, "edge drag arms autoscroll");

        handle_normal(&mut state, KeyCode::Char('/'), KeyModifiers::empty());
        assert_eq!(state.mode, ViewMode::Search);
        assert!(
            state.selection.is_none(),
            "the drag must not outlive Normal"
        );
        assert_eq!(state.drag_autoscroll, 0);

        // The release now falls through the mode guard entirely, so nothing
        // downstream gets a chance to clean up after it.
        handle_event(&mut state, mouse_up(viewport, 2));
        assert!(!state.step_drag_autoscroll());
        assert_eq!(state.offset, 0, "the document must not scroll under search");
    }

    #[test]
    fn help_and_file_picker_cancel_a_drag_too() {
        for code in [KeyCode::F(1), KeyCode::Char('p')] {
            let mut state = make_long_state();
            let viewport = state.viewport() as u16;
            handle_event(&mut state, mouse_down(1, 2));
            handle_event(&mut state, drag_to(viewport + 1, 2));
            key(&mut state, code);
            assert_ne!(state.mode, ViewMode::Normal);
            assert!(state.selection.is_none(), "{code:?}");
            assert_eq!(state.drag_autoscroll, 0, "{code:?}");
        }
    }

    #[test]
    fn stale_drag_does_not_survive_a_mode_round_trip() {
        // Returning to Normal must not restore a selection that never saw its
        // mouse-up: `Moved` bails while `dragging` is set, so the hover cursor
        // would stay dead until the next click.
        let mut state = make_long_state();
        handle_event(&mut state, mouse_down(1, 2));
        handle_normal(&mut state, KeyCode::Char('/'), KeyModifiers::empty());
        handle_event(&mut state, mouse_up(1, 2));
        handle_search(&mut state, KeyCode::Esc);
        assert_eq!(state.mode, ViewMode::Normal);
        assert!(state.selection.is_none_or(|s| !s.dragging));
    }

    #[test]
    fn autoscroll_step_disarms_outside_normal_mode() {
        // The guard stands on its own, independent of `set_mode` clearing the
        // selection — this is the timer the event loop keeps waking up for.
        let mut state = make_long_state();
        let viewport = state.viewport() as u16;
        handle_event(&mut state, mouse_down(1, 2));
        handle_event(&mut state, drag_to(viewport + 1, 2));
        state.mode = ViewMode::Toc;
        assert!(!state.step_drag_autoscroll());
        assert_eq!(state.drag_autoscroll, 0);
        assert_eq!(state.offset, 0);
    }

    #[test]
    fn set_mode_keeps_a_finished_selection_when_returning_to_normal() {
        // Only the way *out* of Normal cancels: a completed selection stays
        // visible as confirmation of what was copied.
        let mut state = make_state_with_lines(vec![text_line("hello")]);
        state.selection = Some(finished_selection((0, 0), (0, 5)));
        state.set_mode(ViewMode::Normal);
        assert!(state.selection.is_some());
    }

    #[test]
    fn selection_pos_clamped_respects_the_slide_window() {
        // Slide 0 covers lines 0..5, so a drag past its end pins to line 4
        // rather than running on into the next slide.
        let state = make_slide_state(0);
        assert_eq!(state.selection_pos_clamped(1, 2), Some((0, 0)));
        assert_eq!(state.selection_pos_clamped(9, 2), Some((4, 0)));
    }

    #[test]
    fn selection_cleared_by_relayout() {
        let mut state = make_state_with_lines(vec![text_line("hello")]);
        state.selection = Some(Selection::new((0, 0), 2));
        state.finalize_layout();
        assert!(
            state.selection.is_none(),
            "relayout must drop stale line indices"
        );
    }

    // ── File list and picker tests ─────────────────────────────────────────

    use crate::file_picker::TestTree;

    #[test]
    fn theme_toggle_switches_and_restores() {
        let mut state = make_state(&[], "# Title", None);
        let (dark, light) = (state.theme.bg, state.alternate_theme.bg);
        assert_ne!(dark, light);
        state.toggle_theme();
        assert_eq!(state.theme.bg, light);
        state.toggle_theme();
        assert_eq!(state.theme.bg, dark);
    }

    fn make_state(files: &[PathBuf], content: &str, picker_root: Option<PathBuf>) -> ViewerState {
        let files: Vec<String> = files
            .iter()
            .map(|file| file.to_str().unwrap().to_string())
            .collect();
        let mut state = ViewerState::new(
            ViewerOptions {
                filename: files.first().cloned().unwrap_or("<stdin>".to_string()),
                files,
                initial_content: content.to_string(),
                theme: crate::theme::Theme::dark(),
                alternate_theme: crate::theme::Theme::light(),
                slide_mode: false,
                line_numbers: false,
                labels: LabelSet::default(),
                width_override: None,
                center: false,
                keys: KeyMap::default(),
                picker_root,
            },
            80,
            24,
        );
        state.rebuild();
        if let Some(picker) = state.file_picker.as_mut() {
            picker.wait_for_scan();
        }
        state
    }

    fn press(state: &mut ViewerState, code: KeyCode, mods: KeyModifiers) -> bool {
        let quit = handle_event(state, Event::Key(event::KeyEvent::new(code, mods)));
        if let Some(picker) = state.file_picker.as_mut() {
            picker.wait_for_scan();
        }
        quit
    }

    fn key(state: &mut ViewerState, code: KeyCode) -> bool {
        press(state, code, KeyModifiers::NONE)
    }

    fn type_text(state: &mut ViewerState, text: &str) {
        for c in text.chars() {
            assert!(!key(state, KeyCode::Char(c)), "{c:?} quit the viewer");
            assert_eq!(state.mode, ViewMode::FilePicker, "{c:?} left the picker");
        }
    }

    fn with_keys(state: &mut ViewerState, config: &str) {
        let (keys, warnings) = KeyMap::from_config(&config.parse().unwrap());
        assert!(warnings.is_empty(), "{warnings:?}");
        state.keys = keys;
    }

    #[test]
    fn configured_keys_run_their_action() {
        let files = [PathBuf::from("a.md")];
        let doc = "# One\n\ntext\n\n".repeat(50);
        let mut state = make_state(&files, &doc, None);
        with_keys(
            &mut state,
            "scroll_down = \"n\"\nquit = \"x\"\nhelp = \"f2\"\ntoc = \"ctrl+o\"",
        );

        key(&mut state, KeyCode::Char('n'));
        assert_eq!(state.offset, 1);
        key(&mut state, KeyCode::Char('j'));
        assert_eq!(state.offset, 1);

        press(&mut state, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_eq!(state.mode, ViewMode::Toc);
        let selected = state.toc_selected;
        key(&mut state, KeyCode::Char('n'));
        assert_eq!(state.toc_selected, selected + 1);
        press(&mut state, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_eq!(state.mode, ViewMode::Normal);

        key(&mut state, KeyCode::Char('/'));
        for c in "nx?".chars() {
            key(&mut state, KeyCode::Char(c));
        }
        assert_eq!(state.search.input_buf, "nx?");
        key(&mut state, KeyCode::F(2));
        assert_eq!(state.mode, ViewMode::Help);
        key(&mut state, KeyCode::Char('x'));
        assert_eq!(state.mode, ViewMode::Search);
        key(&mut state, KeyCode::Esc);

        assert!(!key(&mut state, KeyCode::Char('q')));
        assert!(key(&mut state, KeyCode::Char('x')));
        assert!(press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL));
    }

    #[test]
    fn help_lists_configured_keys() {
        let (keys, _) = KeyMap::from_config(&"scroll_down = \"n\"".parse().unwrap());
        let sections = help_sections(&keys);
        let label = |desc| {
            let mut entries = sections.iter().flat_map(|s| &s.entries);
            entries.find(|(_, d)| *d == desc).unwrap().0.as_str()
        };
        assert_eq!(label("Scroll down one line"), "n");
        assert_eq!(label("Scroll up one line"), "k / ↑");
        assert_eq!(label("Next search match"), "(unbound)");
    }

    #[test]
    fn picker_accepts_every_letter_as_search_input() {
        let tree = TestTree::new(&["a.md", "faq/pipeline.md"]);
        let mut state = make_state(&[], "", Some(tree.0.clone()));
        type_text(&mut state, "qpipe?hj");
        assert_eq!(state.file_picker.as_ref().unwrap().input, "qpipe?hj");
        press(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_text(&mut state, "qpipe");
        assert!(!key(&mut state, KeyCode::Enter));
        assert_eq!(state.mode, ViewMode::Normal);
        assert_eq!(state.content, "faq/pipeline.md");
        assert_eq!(state.current_file_idx, Some(0));
    }

    #[test]
    fn picker_esc_quits_only_without_a_document() {
        let tree = TestTree::new(&["a.md"]);
        let mut state = make_state(&[], "", Some(tree.0.clone()));
        assert!(key(&mut state, KeyCode::Esc));

        key(&mut state, KeyCode::Enter);
        key(&mut state, KeyCode::Char('p'));
        assert_eq!(state.mode, ViewMode::FilePicker);
        assert!(!key(&mut state, KeyCode::Esc));
        assert_eq!(state.mode, ViewMode::Normal);
    }

    #[test]
    fn help_returns_to_the_startup_picker() {
        let tree = TestTree::new(&["a.md"]);
        let mut state = make_state(&[], "", Some(tree.0.clone()));
        key(&mut state, KeyCode::F(1));
        assert_eq!(state.mode, ViewMode::Help);
        assert!(!key(&mut state, KeyCode::Esc));
        assert_eq!(state.mode, ViewMode::FilePicker);
    }

    #[test]
    fn picker_opens_for_a_bare_relative_file_name() {
        // Tests run in the package root. Only the root matters here, so do not
        // wait for a scan of the whole repository.
        let mut state = make_state(&[PathBuf::from("Cargo.toml")], "", None);
        state.open_file_picker();
        assert_eq!(
            state.file_picker.as_ref().unwrap().root,
            Path::new(".").canonicalize().unwrap()
        );
    }

    #[test]
    fn leaving_the_picker_stops_its_scan() {
        let tree = TestTree::new(&["a.md"]);
        let mut state = make_state(&[tree.0.join("a.md")], "a.md", None);
        for code in [KeyCode::Esc, KeyCode::Enter] {
            key(&mut state, KeyCode::Char('p'));
            // Not polled, so the scan counts as running until it is dropped.
            state.file_picker.as_mut().unwrap().refresh();
            handle_event(
                &mut state,
                Event::Key(event::KeyEvent::new(code, KeyModifiers::NONE)),
            );
            assert_eq!(state.mode, ViewMode::Normal);
            assert!(!state.file_picker.as_ref().unwrap().is_scanning());
        }
    }

    #[cfg(unix)]
    #[test]
    fn picker_finds_a_file_opened_through_a_symlink() {
        let tree = TestTree::new(&["docs/a.md", "other/real.md"]);
        let link = tree.0.join("docs/link.md");
        std::os::unix::fs::symlink(tree.0.join("other/real.md"), &link).unwrap();
        let mut state = make_state(&[tree.0.join("docs/a.md")], "", None);
        state.open_path(&link).unwrap();
        assert_eq!(state.content, "other/real.md");
        key(&mut state, KeyCode::Char('p'));
        let picker = state.file_picker.as_ref().unwrap();
        assert_eq!(picker.root, tree.0.join("docs"));
        assert_eq!(picker.selected_path(), Some(link));
    }

    // macOS file systems refuse such names.
    #[cfg(target_os = "linux")]
    #[test]
    fn opening_a_non_utf8_path_says_why_it_failed() {
        use std::os::unix::ffi::OsStrExt;
        let tree = TestTree::new(&[]);
        let name = std::ffi::OsStr::from_bytes(b"\xff.md");
        std::fs::write(tree.0.join(name), "").unwrap();
        let mut state = make_state(&[], "", Some(tree.0.clone()));
        key(&mut state, KeyCode::Enter);
        assert_eq!(state.mode, ViewMode::FilePicker);
        assert!(state.toast.as_ref().unwrap().0.contains("not valid UTF-8"));
    }

    #[test]
    fn directory_named_like_a_json_file_is_not_parsed() {
        let tree = TestTree::new(&["data.json/a.md"]);
        let root = tree.0.join("data.json");
        let mut state = make_state(&[], "", Some(root.clone()));
        state.filename = root.to_str().unwrap().to_string();
        state.rebuild();
        assert!(state.toast.is_none());
        assert!(state.json_view.is_none());
    }

    #[test]
    fn picker_follows_the_document_out_of_an_implicit_root() {
        let tree = TestTree::new(&["docs/a.md", "docs/sub/b.md", "other/c.md"]);
        let mut state = make_state(&[tree.0.join("docs/a.md")], "", None);
        let root = |state: &ViewerState| state.file_picker.as_ref().unwrap().root.clone();
        key(&mut state, KeyCode::Char('p'));
        assert_eq!(root(&state), tree.0.join("docs"));

        state.open_path(&tree.0.join("docs/sub/b.md")).unwrap();
        state.open_file_picker();
        assert_eq!(root(&state), tree.0.join("docs"));

        state.open_path(&tree.0.join("other/c.md")).unwrap();
        state.open_file_picker();
        assert_eq!(root(&state), tree.0.join("other"));

        // A directory from the command line stays.
        let mut state = make_state(&[], "", Some(tree.0.join("docs")));
        state.open_path(&tree.0.join("other/c.md")).unwrap();
        state.open_file_picker();
        assert_eq!(root(&state), tree.0.join("docs"));
    }

    #[test]
    fn failed_open_changes_nothing() {
        let tree = TestTree::new(&["a.md", "bad.md"]);
        std::fs::write(tree.0.join("bad.md"), b"\xff\xfe").unwrap();
        let mut state = make_state(&[tree.0.join("a.md")], "a.md", None);
        assert!(state.open_path(&tree.0.join("bad.md")).is_err());
        assert!(state.open_path(&tree.0.join("missing.md")).is_err());
        assert_eq!(state.files.len(), 1);
        assert_eq!(state.current_file_idx, Some(0));
        assert_eq!(state.content, "a.md");
        assert!(state.nav_history.is_empty());
    }

    #[test]
    fn backspace_returns_from_a_picked_file() {
        let tree = TestTree::new(&["a.md", "b.md"]);
        let mut state = make_state(&[tree.0.join("a.md")], "a.md", None);
        key(&mut state, KeyCode::Char('p'));
        type_text(&mut state, "b.md");
        key(&mut state, KeyCode::Enter);
        assert_eq!(state.content, "b.md");
        key(&mut state, KeyCode::Backspace);
        assert_eq!(state.content, "a.md");
    }

    #[test]
    fn stdin_document_survives_opening_a_file() {
        let tree = TestTree::new(&["a.md"]);
        let mut state = make_state(&[], "- [ ] from stdin", None);
        // No file to write to, so this only changes the document in memory.
        state.toggle_task(2, false);
        state.open_path(&tree.0.join("a.md")).unwrap();
        assert_eq!(state.content, "a.md");
        key(&mut state, KeyCode::Backspace);
        assert_eq!(state.content, "- [x] from stdin");
        assert_eq!(state.filename, "<stdin>");
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.content, "a.md");
        key(&mut state, KeyCode::BackTab);
        assert_eq!(state.content, "- [x] from stdin");
    }

    #[test]
    fn switch_file_checks_bounds_and_wraps() {
        let tree = TestTree::new(&["a.md", "b.md"]);
        let files = [tree.0.join("a.md"), tree.0.join("b.md")];
        let mut state = make_state(&files, "unsaved", None);
        assert!(!state.switch_file(2));
        // Already on screen: not read again.
        assert!(state.switch_file(0));
        assert_eq!(state.content, "unsaved");
        key(&mut state, KeyCode::BackTab);
        assert_eq!(state.current_file_idx, Some(1));
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.current_file_idx, Some(0));
    }

    // ── Frames and the cell diff ──────────────────────────────────────────

    const FRAME_DOC: &str = "# Title\n\n**bold** *it* ~~no~~ `code` [link](http://x) \u{1f469}\u{200d}\u{1f4bb}\n\n\
        > quote\n\n- [x] done\n\n| a | b |\n|---|---|\n| 1 | \u{65e5} |\n\n\
        ```rust\nfn main() {}\n```\n\n## Next\n\nTODO: later\n\n![alt](img.png)\n";

    // ── Reminders ─────────────────────────────────────────────────────────

    const REMINDERS_DOC: &str = "TODO: first thing\nthat goes on\n\nplain\n\n\
        - FIXME: in a list\n- next item\n\n\
        > LATER: quoted\n\n\
        a WONTFIX: one and TODO: two\n\n\
        | a | b |\n|---|---|\n| FIXME: cell | other |\n\n\
        `TODO: code`\n";

    fn reminders(state: &ViewerState) -> Vec<(String, &str)> {
        state
            .reminder_entries
            .iter()
            .map(|entry| {
                (
                    state.labels.word(entry.reminder.label).to_string(),
                    &*entry.reminder.text,
                )
            })
            .collect()
    }

    #[test]
    fn reminders_list_labels_with_the_text_after_them() {
        let state = make_state(&[], REMINDERS_DOC, None);
        let expected = [
            ("TODO", "first thing that goes on"),
            ("FIXME", "in a list"),
            ("LATER", "quoted"),
            ("WONTFIX", "one and"),
            ("TODO", "two"),
            ("FIXME", "cell"),
        ];
        let expected: Vec<(String, &str)> = expected
            .iter()
            .map(|(word, text)| (word.to_string(), *text))
            .collect();
        assert_eq!(reminders(&state), expected);

        for entry in &state.reminder_entries {
            let line = &state.wrapped[entry.line_idx];
            let word = format!("{}:", state.labels.word(entry.reminder.label));
            assert!(line.spans.iter().any(|span| span.text == word), "{entry:?}");
        }
    }

    #[test]
    fn reminders_survive_wrapping() {
        let content = format!("{}\n\nTODO: {}", "filler ".repeat(40), "word ".repeat(40));
        let mut state = make_state(&[], &content, None);
        for cols in [80, 20, 12] {
            state.cols = cols;
            state.rebuild();
            let entries = reminders(&state);
            assert_eq!(entries.len(), 1, "{cols} columns");
            assert_eq!(entries[0].0, "TODO");
            assert!(entries[0].1.starts_with("word word"), "{entries:?}");
            let line = &state.wrapped[state.reminder_entries[0].line_idx];
            assert!(line.spans.iter().any(|span| span.style.label.is_some()));
        }
    }

    #[test]
    fn reminders_picker_jumps_to_the_label() {
        let content = format!("TODO: top\n\n{}FIXME: bottom\n", "text\n\n".repeat(60));
        let mut state = make_state(&[], &content, None);
        key(&mut state, KeyCode::Char('r'));
        assert_eq!(state.mode, ViewMode::Reminders);
        assert_eq!(state.reminder_selected, 0);

        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Down);
        assert_eq!(state.reminder_selected, 1);
        let screen = screen_text(&mut state).join("\n");
        assert!(screen.contains("Reminders (2/2)"), "{screen}");
        assert!(screen.contains("▸ FIXME: bottom"), "{screen}");
        assert!(screen.contains("TODO:  top"), "{screen}");

        key(&mut state, KeyCode::Enter);
        assert_eq!(state.mode, ViewMode::Normal);
        assert_eq!(state.offset, state.max_offset());
        let target = state.reminder_entries[1].line_idx;
        assert!((state.offset..state.offset + state.viewport()).contains(&target));

        // Opened again, the picker starts at the label on screen
        key(&mut state, KeyCode::Char('r'));
        assert_eq!(state.reminder_selected, 1);
        key(&mut state, KeyCode::Char('r'));
        assert_eq!(state.mode, ViewMode::Normal);
    }

    #[test]
    fn reminders_picker_needs_labels() {
        let mut state = make_state(&[], "todo: nothing here", None);
        key(&mut state, KeyCode::Char('r'));
        assert_eq!(state.mode, ViewMode::Normal);
        assert!(state.toast.is_some());

        // A reload can take the labels away while the picker is open
        let mut state = make_state(&[], "TODO: a", None);
        key(&mut state, KeyCode::Char('r'));
        assert_eq!(state.mode, ViewMode::Reminders);
        state.content = "done".to_string();
        state.rebuild();
        assert_eq!(state.mode, ViewMode::Normal);
    }

    #[test]
    fn reminder_text_does_not_depend_on_the_width() {
        let long = "some text that is long enough to wrap on a narrow terminal";
        for (doc, expected) in [
            (format!("- TODO: {long}\n- next"), long.to_string()),
            (format!("- [ ] TODO: {long}\n- [ ] next"), long.to_string()),
            (format!("- TODO: {long}\n  - nested"), long.to_string()),
            (format!("> - TODO: {long}\n> - next"), long.to_string()),
            (format!("> TODO: {long}\n\nnext"), long.to_string()),
            (format!("# TODO: {long}\nnext"), long.to_string()),
            (
                format!("Term\n: TODO: {long}\n: next {long}"),
                long.to_string(),
            ),
            (
                format!("- TODO: {long}  \n  {long}\n- next"),
                format!("{long} {long}"),
            ),
            // A blank line in a blockquote ends the paragraph as well
            (format!("> TODO: {long}\n>\n> next"), long.to_string()),
            // Display math has a blank line below it, but is in the paragraph
            (
                format!("TODO: a\n$$\nx\n$$\n{long}\n\nnext"),
                format!("a x {long}"),
            ),
            (
                format!("> TODO: a\n> $$x$$\n> {long}\n>\n> next"),
                format!("a x {long}"),
            ),
            ("TODO: a $$x$$\n\nnext".to_string(), "a x".to_string()),
            ("- TODO: a $$x$$\n- next".to_string(), "a x".to_string()),
            ("- TODO: a $$x$$\n  > next".to_string(), "a x".to_string()),
            // A block in a tight list item ends its text
            (format!("- TODO: {long}\n  > next"), long.to_string()),
            (format!("> - TODO: {long}\n>   > next"), long.to_string()),
            (
                format!("- TODO: {long}\n  ```\n  code\n  ```\n  next"),
                long.to_string(),
            ),
            // Cells of a table wrap on their own
            (
                format!("| a | b |\n|---|---|\n| TODO: {long} | {long} |\n| c | d |"),
                long.to_string(),
            ),
            (
                format!("| a | b |\n|---|---|\n| {long} | TODO: {long} |\n| c | d |"),
                long.to_string(),
            ),
            (format!("TODO: a<br>{long}\n\nnext"), format!("a {long}")),
            // Wrapping breaks a word that is too long without a space
            (format!("TODO: {}", "x".repeat(100)), "x".repeat(100)),
        ] {
            let mut state = make_state(&[], &doc, None);
            for cols in [200, 80, 30, 14] {
                state.cols = cols;
                state.rebuild();
                let expected = vec![("TODO".to_string(), &*expected)];
                assert_eq!(reminders(&state), expected, "{doc:?} at {cols} columns");
            }
        }
    }

    #[test]
    fn reminders_list_page_and_end_keys() {
        let mut state = make_state(&[], &"TODO: item\n\n".repeat(60), None);
        key(&mut state, KeyCode::Char('r'));
        let page = state.reminders_visible_entries();
        assert!(page < 59);
        for (code, expected) in [
            (KeyCode::PageDown, page),
            (KeyCode::PageUp, 0),
            (KeyCode::End, 59),
            (KeyCode::PageDown, 59),
            (KeyCode::PageUp, 59 - page),
            (KeyCode::Home, 0),
        ] {
            key(&mut state, code);
            assert_eq!(state.reminder_selected, expected, "{code:?}");
            let shown = state.reminder_scroll..state.reminder_scroll + page;
            assert!(shown.contains(&expected), "{code:?}");
        }
    }

    #[test]
    fn repeated_labels_stay_apart_when_wrapped() {
        let mut state = make_state(&[], "TODO: TODO: word", None);
        // Narrower than the label, wrapping splits the label itself
        for cols in [80, 8, 6, 5, 4] {
            state.cols = cols;
            state.rebuild();
            let expected = [("TODO".to_string(), ""), ("TODO".to_string(), "word")];
            assert_eq!(reminders(&state), expected, "{cols} columns");
        }
    }

    #[test]
    fn reminders_list_shows_where_it_has_more() {
        let mut state = make_state(&[], &"TODO: item\n\n".repeat(60), None);
        key(&mut state, KeyCode::Char('r'));
        let screen = screen_text(&mut state).join("\n");
        assert!(screen.contains(" ▼ "), "{screen}");
        key(&mut state, KeyCode::End);
        let screen = screen_text(&mut state).join("\n");
        assert!(screen.contains(" ▲ "), "{screen}");
    }

    #[test]
    fn reminders_are_not_available_in_slide_mode() {
        let mut state = make_state(&[], "TODO: a", None);
        state.slide_mode = true;
        state.rebuild();
        key(&mut state, KeyCode::Char('r'));
        assert_eq!(state.mode, ViewMode::Normal);
        assert!(state.toast.is_none());
    }

    #[test]
    fn a_label_without_a_reminder_is_left_out() {
        let state = make_state(&[], "TODO: a\n\nTODO: b", None);
        let known = &state.doc_info.reminders[..1];
        assert_eq!(collect_reminders(&state.wrapped, known).len(), 1);
    }

    #[test]
    fn copied_lists_have_every_line_of_their_items() {
        let state = make_state(&[], "- a<br>b\n  - c\n- d", None);
        assert_eq!(state.list_text(1), "  • a\n    b\n      • c\n  • d");
    }

    #[test]
    fn reminders_toast_says_why_the_list_is_empty() {
        let toast = |state: &mut ViewerState| {
            key(state, KeyCode::Char('r'));
            assert_eq!(state.mode, ViewMode::Normal);
            format!("{:?}", state.toast)
        };
        let mut state = make_state(&[], "plain", None);
        assert!(toast(&mut state).contains("No labels"));

        let mut state = make_state(&[], "TODO: a", None);
        state.labels = LabelSet::none();
        state.rebuild();
        assert!(toast(&mut state).contains("turned off"));

        let mut state = make_state(&[], "plain", None);
        state.json_view = Some(crate::json::JsonViewState::new());
        assert!(toast(&mut state).contains("JSON"));
    }

    #[test]
    fn mouse_wheel_moves_through_the_reminders() {
        let mut state = make_state(&[], "TODO: a\n\nTODO: b", None);
        key(&mut state, KeyCode::Char('r'));
        handle_event(&mut state, mouse(MouseEventKind::ScrollDown, 1, 2));
        assert_eq!(state.reminder_selected, 1);
        handle_event(&mut state, mouse(MouseEventKind::ScrollUp, 1, 2));
        assert_eq!(state.reminder_selected, 0);
    }

    #[test]
    fn reminder_text_goes_on_after_an_image() {
        let state = make_state(&[], "TODO: see ![alt](i.png) end\n\nnext", None);
        assert_eq!(reminders(&state), [("TODO".to_string(), "see alt end")]);

        let state = make_state(&[], "- TODO: see ![alt](i.png)\n- ![b](i.png)", None);
        assert_eq!(reminders(&state), [("TODO".to_string(), "see alt")]);
    }

    #[test]
    fn open_reminders_follow_a_reload_and_a_resize() {
        let mut state = make_state(&[], &"TODO: item\n\n".repeat(60), None);
        key(&mut state, KeyCode::Char('r'));
        key(&mut state, KeyCode::End);

        // The selected entry stays on screen in a lower terminal
        handle_event(&mut state, Event::Resize(80, 12));
        let screen = screen_text(&mut state).join("\n");
        assert!(screen.contains("▸ TODO: item"), "{screen}");

        state.content = "TODO: a\n\nTODO: b\n\nTODO: c\n".to_string();
        state.rebuild();
        assert_eq!((state.reminder_selected, state.reminder_scroll), (2, 0));
        let screen = screen_text(&mut state).join("\n");
        assert!(screen.contains("Reminders (3/3)"), "{screen}");
        assert!(screen.contains("▸ TODO: c"), "{screen}");
    }

    #[test]
    fn reminders_overlay_keeps_its_borders_when_narrow() {
        let escapes = regex::Regex::new("\x1b\\[[0-9;?]*[A-Za-z]").unwrap();
        let moves = regex::Regex::new("\x1b\\[[0-9]+;[0-9]+H").unwrap();
        for cols in [80, 44, 30, 20] {
            let mut state = make_state(&[], "TODO: some long text to cut off", None);
            state.cols = cols;
            state.rebuild();
            key(&mut state, KeyCode::Char('r'));

            let mut out = Vec::new();
            render_reminders_overlay(&mut out, &state).unwrap();
            let out = String::from_utf8(out).unwrap();
            let widths: Vec<usize> = moves
                .split(&out)
                .skip(1)
                .map(|row| escapes.replace_all(row, "").width())
                .collect();
            assert_eq!(widths.len(), 3);
            assert!(widths.iter().all(|w| *w == widths[0]), "{cols}: {widths:?}");
        }
    }

    #[test]
    fn reminders_key_can_be_changed() {
        let mut state = make_state(&[], "TODO: a", None);
        let table: toml::Table = "reminders = \"x\"".parse().unwrap();
        state.keys = KeyMap::from_config(&table).0;
        key(&mut state, KeyCode::Char('r'));
        assert_eq!(state.mode, ViewMode::Normal);
        key(&mut state, KeyCode::Char('x'));
        assert_eq!(state.mode, ViewMode::Reminders);
        key(&mut state, KeyCode::Char('x'));
        assert_eq!(state.mode, ViewMode::Normal);
    }

    fn frame(state: &mut ViewerState) -> Vec<u8> {
        let mut frame = Vec::new();
        render_frame(&mut frame, state).unwrap();
        frame
    }

    #[test]
    fn inline_backgrounds_do_not_fill_the_row() {
        let long = format!("=={}==", "word ".repeat(40).trim_end());
        for doc in ["==a b==", "`a b`", &long] {
            let state = make_state(&[], doc, None);
            assert!(
                state
                    .wrapped
                    .iter()
                    .all(|line| code_fill_bg(line, &state.theme).is_none()),
                "{doc:?}"
            );
        }
    }

    #[test]
    fn wrapped_code_fills_the_row() {
        let doc = format!("```\n{}\n```", "word ".repeat(60));
        let state = make_state(&[], &doc, None);
        assert!(
            state
                .wrapped
                .iter()
                .any(|line| code_fill_bg(line, &state.theme) == Some(state.theme.code_bg))
        );
    }

    /// An escape sequence that `Screen` doesn't know turns every redraw into a
    /// full repaint, which flickers but looks right otherwise.
    #[test]
    fn frames_without_images_can_be_diffed_in_every_mode() {
        use crate::image::ImageProtocol;
        for protocol in [
            ImageProtocol::HalfBlock,
            ImageProtocol::Kitty,
            ImageProtocol::KittyUnicode,
        ] {
            for &mode in ALL_MODES {
                let mut state = make_state(&[], FRAME_DOC, None);
                state.image_cache.set_protocol(protocol);
                let opener = match mode {
                    ViewMode::Normal => None,
                    ViewMode::Search => Some('/'),
                    ViewMode::Toc => Some('o'),
                    ViewMode::LinkPicker => Some('f'),
                    ViewMode::Reminders => Some('r'),
                    ViewMode::FuzzyHeading => Some(':'),
                    ViewMode::FilePicker => Some('p'),
                    ViewMode::Help => Some('?'),
                };
                if let Some(c) = opener {
                    key(&mut state, KeyCode::Char(c));
                }
                assert_eq!(state.mode, mode);
                state.set_toast("toast");
                let frame = frame(&mut state);
                assert!(
                    crate::screen::can_diff(&frame, 80, 24),
                    "{protocol:?} {mode:?}"
                );
            }
        }
    }

    #[test]
    fn kitty_placements_are_deleted_once_after_a_frame_with_images() {
        let mut state = make_state(&[], "text", None);
        state
            .image_cache
            .set_protocol(crate::image::ImageProtocol::Kitty);
        state.images_on_screen = true;
        // Also when an overlay opens on top of the images
        state.set_mode(ViewMode::Help);
        let mut clear = || {
            let mut out = Vec::new();
            clear_image_placements(&mut out, &mut state).unwrap();
            out
        };
        assert_eq!(clear(), b"\x1b_Ga=d,d=a\x1b\\");
        assert_eq!(clear(), b"");
    }

    #[test]
    fn display_width_limits_the_whole_frame() {
        let mut state = make_state(&[], "![alt](/no/such.png)", None);
        state.width_override = Some(100);
        handle_event(&mut state, Event::Resize(200, 24));
        assert_eq!((state.cols, state.content_width()), (100, 96));

        let frame = String::from_utf8(frame(&mut state)).unwrap();
        let label = "[ Loading: alt ]";
        let pad = " ".repeat((96 - label.len()) / 2);
        assert!(frame.contains(&format!("m{pad}{label}")), "{frame:?}");

        // A narrower terminal wins, and the width comes back with the space.
        handle_event(&mut state, Event::Resize(60, 24));
        assert_eq!(state.cols, 60);
        handle_event(&mut state, Event::Resize(200, 24));
        assert_eq!(state.cols, 100);
    }

    #[test]
    fn columns_past_the_frame_are_not_the_scrollbar() {
        let mut state = make_state(&[], &"line\n\n".repeat(100), None);
        state.width_override = Some(60);
        handle_event(&mut state, Event::Resize(80, 24));
        assert_eq!(state.scrollbar_row_at(5, 59), Some(4));
        assert_eq!(state.scrollbar_row_at(5, 60), None);
    }

    #[test]
    fn centered_frame_moves_with_the_terminal_width() {
        let mut state = make_state(&[], "text", None);
        state.width_override = Some(60);
        state.center = true;
        for (term_cols, left) in [(100, 20), (81, 10), (60, 0), (40, 0)] {
            handle_event(&mut state, Event::Resize(term_cols, 24));
            assert_eq!(state.area().left, left, "{term_cols}");
        }
        state.center = false;
        handle_event(&mut state, Event::Resize(100, 24));
        assert_eq!(state.area().left, 0);
    }

    #[test]
    fn mouse_follows_the_centered_frame() {
        let mut state = make_state(&[], &"some words\n\n".repeat(100), None);
        state.width_override = Some(60);
        state.center = true;
        handle_event(&mut state, Event::Resize(100, 24));

        // The frame starts at column 20, its text at column 22.
        handle_event(&mut state, mouse_down(1, 22 + 5));
        assert_eq!(state.selection.unwrap().anchor, (0, 5));
        handle_event(&mut state, mouse_up(1, 22 + 5));
        // A drag may leave the frame.
        handle_event(&mut state, mouse_down(1, 22 + 5));
        handle_event(&mut state, drag_to(1, 3));
        assert_eq!(state.selection.unwrap().cursor, (0, 0));
        state.selection = None;

        handle_event(&mut state, mouse_down(12, 59));
        assert!(state.scrollbar_drag.is_none());
        handle_event(&mut state, mouse_up(12, 59));
        // Right of the frame
        handle_event(&mut state, mouse_down(12, 80));
        assert!(state.scrollbar_drag.is_none());
        handle_event(&mut state, mouse_up(12, 80));
        handle_event(&mut state, mouse_down(12, 79));
        assert!(state.scrollbar_drag.is_some());
        assert!(state.offset > 0);
    }

    #[test]
    fn clicks_in_the_margins_do_nothing() {
        for center in [true, false] {
            let mut state = make_task_state();
            state.width_override = Some(60);
            state.center = center;
            state.term_cols = 100;
            state.cols = 60;
            state.rows = 24;
            let left = state.area().left;
            let before = state.content.clone();
            let margins = (0..left).chain(left + 60..100);
            for col in margins {
                handle_event(&mut state, mouse_down(1, col));
                assert!(state.selection.is_none(), "{col}");
                handle_event(&mut state, mouse_up(1, col));
                assert_eq!(state.content, before, "{col}");
                handle_event(&mut state, mouse(MouseEventKind::Moved, 1, col));
                assert!(!state.cursor_on_clickable, "{col}");
            }
            // On the frame, the same row does react.
            handle_event(&mut state, mouse_down(1, left + 2));
            handle_event(&mut state, mouse_up(1, left + 2));
            assert_ne!(state.content, before);
        }
    }

    #[test]
    fn tabs_are_expanded_when_drawn_but_kept_in_the_text() {
        assert_eq!(expand_tabs("a\tb\t\tc", 2), "a     b               c");
        assert_eq!(expand_tabs("日\tx", 0), "日      x");

        let mut state = make_state(&[], "```\na\tb\n```\n\nx **y\tz**", None);
        let frame = String::from_utf8(frame(&mut state)).unwrap();
        assert!(!frame.contains('\t'), "{frame:?}");
        // "x y" ends at column 5 of the frame.
        assert!(frame.contains("y   z"), "{frame:?}");
        assert!(state.wrapped.iter().any(|line| {
            let text: String = line.spans.iter().map(|s| s.text.as_str()).collect();
            text.contains("a\tb")
        }));
    }

    #[test]
    fn resize_to_the_same_size_repaints() {
        let mut state = make_state(&[], "text", None);
        let present = |state: &mut ViewerState| {
            let frame = frame(state);
            let mut out = Vec::new();
            state
                .screen
                .present(&mut out, b"", &frame, state.area())
                .unwrap();
            String::from_utf8(out).unwrap()
        };
        assert!(present(&mut state).contains("text"));
        assert_eq!(present(&mut state), "");
        handle_event(&mut state, Event::Resize(80, 24));
        assert!(present(&mut state).contains("text"));
    }

    // ── Scrolling sideways ────────────────────────────────────────────────

    /// A table of 10 columns, `a0` to `a9`, that is twice as wide as the
    /// display, between two paragraphs. The last cell is a link.
    fn wide_table() -> String {
        let row = |name: &str, last: &str| {
            let cells: Vec<String> = (0..9)
                .map(|i| format!("{name}{i} {}", "x".repeat(9)))
                .collect();
            format!("| {} | {last} |\n", cells.join(" | "))
        };
        format!(
            "before\n\n{}|{}\n{}\nafter\n",
            row("a", "a9"),
            "---|".repeat(10),
            row("b", "[b9](http://x)"),
        )
    }

    /// The border next to each line that has a mark, and the text of the line.
    fn marked_rows(state: &mut ViewerState) -> Vec<String> {
        screen_text(state)
            .iter()
            .filter(|row| row.starts_with(['┃', '╿', '╽']))
            .map(|row| {
                let text = row.trim_end_matches(['│', '┃', ' ']);
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            })
            .collect()
    }

    fn toast(state: &ViewerState) -> &str {
        state.toast.as_ref().map_or("", |(text, _)| text)
    }

    #[test]
    fn a_reload_marks_what_changed_since_the_file_was_opened() {
        let mut state = make_state(&[], "# Title\n\none\n\ntwo\n\nthree\n\nfour\n", None);
        assert!(marked_rows(&mut state).is_empty());

        state.reload("# Title\n\nONE\n\ntwo\n\nthree\n\nfour\n".to_string());
        assert_eq!(toast(&state), "File reloaded · 1 change");
        state.toast = None;
        assert_eq!(marked_rows(&mut state), ["┃ ONE"]);

        // The first change is still there after the second
        state.reload("# Title\n\nONE\n\ntwo\n\nfour\n\nfive\n".to_string());
        assert_eq!(toast(&state), "File reloaded · 3 changes");
        state.toast = None;
        assert_eq!(marked_rows(&mut state), ["┃ ONE", "╿ four", "┃ five"]);

        state.reload("# Title\n\none\n\ntwo\n\nthree\n\nfour\n".to_string());
        assert_eq!(toast(&state), "File reloaded");
        state.toast = None;
        assert!(marked_rows(&mut state).is_empty());
    }

    #[test]
    fn changes_of_text_that_is_not_shown_are_not_marked() {
        for (old, new) in [
            ("one\n\n<!-- a -->\n\ntwo\n", "one\n\n<!-- b -->\n\ntwo\n"),
            ("one\n\n<!-- a -->\n\ntwo\n", "one\n\ntwo\n"),
            (
                "[a][r]\n\ntwo\n\n[r]: x.md\n",
                "[a][r]\n\ntwo\n\n[r]: y.md\n",
            ),
            ("one  \n\ntwo\n", "one\n\ntwo\n"),
        ] {
            let mut state = make_state(&[], old, None);
            state.reload(new.to_string());
            assert_eq!(toast(&state), "File reloaded", "{old:?}");
            state.toast = None;
            assert!(marked_rows(&mut state).is_empty(), "{old:?}");
        }

        // Text that was replaced by a comment is gone, also after another reload
        let mut state = make_state(&[], "one\n\nold\n\ntwo\n", None);
        for comment in ["a", "b"] {
            state.reload(format!("one\n\n<!-- {comment} -->\n\ntwo\n"));
            state.toast = None;
            assert_eq!(marked_rows(&mut state), ["╿ two"]);
        }
        // From here on, the comment is what it was before
        key(&mut state, KeyCode::Char('x'));
        state.reload("one\n\n<!-- c -->\n\ntwo\n".to_string());
        assert_eq!(toast(&state), "File reloaded");
    }

    #[test]
    fn text_that_is_commented_out_or_in_is_marked() {
        let shown = "one\n\na\n\nb\n\ntwo\n\nthree\n";
        let hidden = "one\n\n<!--\na\n\nb\n-->\n\ntwo\n\nthree\n";
        for (old, new, marks) in [
            (shown, hidden, vec!["╿ two"]),
            (hidden, shown, vec!["┃ a", "", "┃ b"]),
        ] {
            let mut state = make_state(&[], old, None);
            state.reload(new.to_string());
            assert_eq!(toast(&state), "File reloaded · 1 change", "{new:?}");
            state.toast = None;
            assert_eq!(marked_rows(&mut state), marks, "{new:?}");

            // Changes with only a blank line in between stay apart
            state.reload(new.replace("one", "ONE").replace("three", "THREE"));
            assert_eq!(toast(&state), "File reloaded · 3 changes", "{new:?}");

            state.reload(old.to_string());
            assert_eq!(toast(&state), "File reloaded");
        }
    }

    #[test]
    fn only_the_changed_row_of_a_table_is_marked() {
        for table in [
            "| a |\n|---|\n| b |\n| c |\n| ![i](x.png) |\n",
            "- | a |\n  |---|\n  | b |\n  | c |\n",
        ] {
            let mut state = make_state(&[], table, None);
            state.reload(table.replace("| b |", "| B |"));
            assert_eq!(toast(&state), "File reloaded · 1 change", "{table:?}");
            state.toast = None;
            let rows = marked_rows(&mut state);
            assert_eq!(rows.len(), 1, "{table:?}: {rows:?}");
            assert!(rows[0].contains('B'), "{table:?}: {rows:?}");
        }
    }

    #[test]
    fn deleting_everything_is_told() {
        let mut state = make_state(&[], "one\n\ntwo\n", None);
        state.reload("<!--\none\n\ntwo\n-->\n".to_string());
        assert_eq!(toast(&state), "File reloaded · no text is left");
        state.reload(String::new());
        assert_eq!(toast(&state), "File reloaded · no text is left");
        // An editor may empty the file before it writes the new content
        state.reload("one\n\nTWO\n".to_string());
        assert_eq!(toast(&state), "File reloaded · 1 change");
        state.toast = None;
        assert_eq!(marked_rows(&mut state), ["┃ TWO"]);
    }

    #[test]
    fn marks_follow_a_resize() {
        let mut state = make_state(&[], "one\n\ntwo\n", None);
        state.reload(format!("one\n\n{}\n\ntwo\n", "word ".repeat(30)));
        state.toast = None;
        assert_eq!(marked_rows(&mut state).len(), 2);
        handle_event(&mut state, Event::Resize(44, 24));
        assert_eq!(marked_rows(&mut state).len(), 4);
    }

    #[test]
    fn change_keys_go_around_and_clear() {
        let old: String = (0..60).map(|i| format!("line {i}\n\n")).collect();
        let new = old
            .replace("line 5\n", "new 5\n")
            .replace("line 30\n", "new 30\n")
            .replace("line 58\n", "new 58\n")
            .replace("line 59\n", "new 59\n");
        let mut state = make_state(&[], &old, None);
        key(&mut state, KeyCode::Char('}'));
        assert_eq!(toast(&state), "No changes are marked");

        state.reload(new);
        // The last two are both on the last screen
        assert_eq!(state.change_marks.starts.len(), 4);
        for (c, expected) in [
            ('}', 1),
            ('}', 2),
            ('}', 3),
            ('}', 4),
            ('}', 1),
            ('{', 4),
            ('{', 3),
        ] {
            key(&mut state, KeyCode::Char(c));
            assert_eq!(toast(&state), format!("Change {expected}/4"));
            let line = state.change_marks.starts[expected - 1];
            assert!((state.offset..state.offset + state.viewport()).contains(&line));
        }

        // After scrolling away it goes on from what is on screen
        key(&mut state, KeyCode::Home);
        key(&mut state, KeyCode::Char('}'));
        assert_eq!(toast(&state), "Change 1/4");
        key(&mut state, KeyCode::Home);
        for _ in 0..2 {
            key(&mut state, KeyCode::PageDown);
        }
        key(&mut state, KeyCode::Char('{'));
        assert_eq!(toast(&state), "Change 1/4");

        key(&mut state, KeyCode::Char('x'));
        assert_eq!(toast(&state), "Change marks cleared");
        state.toast = None;
        assert!(marked_rows(&mut state).is_empty());
        // Changes from here on are marked again
        let content = state.content.replace("line 0\n", "new 0\n");
        state.reload(content);
        assert_eq!(toast(&state), "File reloaded · 1 change");
    }

    #[test]
    fn a_ticked_checkbox_is_not_marked() {
        let mut state = make_state(&[], "top\n\n- [ ] a\n- [ ] b\n", None);
        let tick = |state: &mut ViewerState, text: &str| {
            let at = state.content.find(text).unwrap();
            state.toggle_task(at, false);
            assert_eq!(&state.content[at..at + 3], "[x]");
        };
        // The line of the checkbox is another one before the change
        state.reload("top\n\nnew\n\n- [ ] a\n- [ ] b\n".to_string());
        tick(&mut state, "[ ] b");
        assert_eq!(state.baseline, "top\n\n- [ ] a\n- [x] b\n");
        state.reload("top\n\nnew\n\n- [ ] a\n- [x] b\n- c\n".to_string());
        state.toast = None;
        assert_eq!(marked_rows(&mut state), ["┃ new", "┃ • c"]);
    }

    #[test]
    fn a_ticked_checkbox_is_not_marked_with_other_line_endings() {
        let mut state = make_state(&[], "top\r\n\r\n- [ ] a\r\n", None);
        state.reload("top\n\nnew\n\n- [ ] a\n".to_string());
        let at = state.content.find("[ ]").unwrap();
        state.toggle_task(at, false);
        assert_eq!(state.baseline, "top\r\n\r\n- [x] a\r\n");
    }

    #[test]
    fn undoing_a_change_with_a_checkbox_removes_its_mark() {
        let mut state = make_state(&[], "- [ ] a\n- [ ] b\n", None);
        state.reload("- [x] a\n- [ ] b\n".to_string());
        assert_eq!(state.change_marks.starts.len(), 1);
        state.toggle_task(state.content.find("[x]").unwrap(), true);
        assert_eq!(state.content, state.baseline);
        state.toast = None;
        assert!(marked_rows(&mut state).is_empty());
    }

    #[test]
    fn change_keys_work_in_slide_mode() {
        // The last slide has two changes, which are one stop
        let old = "# one\n\na\n\n---\n\n# two\n\nb\n\n---\n\n# three\n\nc\n\nd\n\ne\n";
        let mut state = make_state(&[], old, None);
        state.slide_mode = true;
        state.rebuild();
        state.reload(
            old.replace("\na\n", "\nA\n")
                .replace("\nc\n", "\nC\n")
                .replace("\ne\n", "\nE\n"),
        );
        assert_eq!(state.change_marks.starts.len(), 3);
        state.go_to_slide(1);
        for (c, change, slide) in [('}', 2, 2), ('}', 1, 0), ('{', 2, 2), ('{', 1, 0)] {
            key(&mut state, KeyCode::Char(c));
            assert_eq!(toast(&state), format!("Changed slide {change}/2"));
            assert_eq!(state.current_slide, slide);
        }
        // After changing the slide it goes on from there
        state.go_to_slide(1);
        key(&mut state, KeyCode::Char('{'));
        assert_eq!(state.current_slide, 0);

        state.toast = None;
        assert_eq!(marked_rows(&mut state), ["┃ A"]);
        key(&mut state, KeyCode::Char('x'));
        assert_eq!(toast(&state), "Change marks cleared");
        state.toast = None;
        assert!(marked_rows(&mut state).is_empty());
    }

    #[test]
    fn opening_another_file_clears_the_marks() {
        let dir = std::env::temp_dir().join(format!("mdterm-marks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = [dir.join("a.md"), dir.join("b.md")];
        for file in &files {
            std::fs::write(file, "one\n").unwrap();
        }
        let mut state = make_state(&files, "one\n", None);
        state.reload("two\n".to_string());
        assert_eq!(state.change_marks.starts.len(), 1);
        assert!(state.switch_file(1));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(state.baseline, "one\n");
        assert!(state.changes.is_empty());
        assert!(state.change_marks.starts.is_empty());
    }

    #[test]
    fn json_has_no_marks() {
        let mut state = make_state(&[PathBuf::from("a.json")], "{\"a\": 1}", None);
        state.reload("{\"a\": 2}".to_string());
        assert!(state.changes.is_empty());
        assert_eq!(toast(&state), "File reloaded");
        assert!(marked_rows(&mut state).is_empty());
    }

    /// The text on screen, by row.
    fn screen_text(state: &mut ViewerState) -> Vec<String> {
        let frame = String::from_utf8(frame(state)).unwrap();
        let escapes = regex::Regex::new("\x1b(\\[[0-9;?]*[A-Za-z]|\\][^\x1b]*\x1b\\\\)").unwrap();
        // Every row starts with a cursor movement to its first column
        let rows = regex::Regex::new("\x1b\\[[0-9]+;1H").unwrap();
        rows.split(&frame)
            .skip(1)
            .map(|row| escapes.replace_all(row, "").into_owned())
            .collect()
    }

    #[test]
    fn wide_tables_scroll_to_both_ends() {
        let mut state = make_state(&[], &wide_table(), None);
        let header = |state: &mut ViewerState| {
            let rows = screen_text(state);
            for row in &rows {
                assert_eq!(UnicodeWidthStr::width(row.as_str()), 80, "{row:?}");
            }
            assert!(rows[1].starts_with("│ before "), "{:?}", rows[1]);
            rows[4].clone()
        };
        let row = header(&mut state);
        assert!(row.starts_with("│   │ a0 "), "{row:?}");
        assert!(row.ends_with("›│"), "{row:?}");
        assert!(screen_text(&mut state)[23].contains("←/→ scroll"));

        key(&mut state, KeyCode::Left);
        assert_eq!(state.h_offset, 0);
        key(&mut state, KeyCode::Right);
        let row = header(&mut state);
        assert!(row.starts_with("│‹") && row.ends_with("›│"), "{row:?}");

        for _ in 0..50 {
            key(&mut state, KeyCode::Char('>'));
        }
        let row = header(&mut state);
        assert!(row.starts_with("│‹") && row.contains(" a9 "), "{row:?}");
        assert!(row.ends_with("│ │"), "{row:?}");

        // The way back starts at once
        let end = state.h_offset;
        key(&mut state, KeyCode::Left);
        assert_eq!(state.h_offset, end - H_KEY_STEP as usize);
    }

    #[test]
    fn wide_diagrams_scroll() {
        let nodes: Vec<String> = (0..12).map(|i| format!("N{i}[Node number {i}]")).collect();
        let doc = format!("```mermaid\ngraph LR\n{}\n```", nodes.join(" --> "));
        let mut state = make_state(&[], &doc, None);
        assert!(state.max_h_offset() > 0);
        assert!(!screen_text(&mut state).concat().contains("Node number 11"));
        for _ in 0..100 {
            key(&mut state, KeyCode::Right);
        }
        assert!(screen_text(&mut state).concat().contains("Node number 11"));
    }

    #[test]
    fn nothing_scrolls_sideways_without_a_wide_block() {
        let mut state = make_state(&[], &format!("{}\n\n| a |\n|--|", "word ".repeat(90)), None);
        key(&mut state, KeyCode::Right);
        assert_eq!(state.h_offset, 0);
        assert!(!screen_text(&mut state)[23].contains("scroll"));
    }

    #[test]
    fn mouse_positions_follow_the_sideways_scroll() {
        let mut state = make_state(&[], &wide_table(), None);
        for _ in 0..50 {
            key(&mut state, KeyCode::Right);
        }
        let row = 6;
        let text = &screen_text(&mut state)[row];
        let col = UnicodeWidthStr::width(&text[..text.find("b9").unwrap()]);
        assert_eq!(state.link_at_position(row, col), Some("http://x"));
        assert_eq!(state.link_at_position(row, col - 3), None);

        let from = state.selection_pos_at(row, col).unwrap();
        let to = state.selection_pos_at(row, col + 2).unwrap();
        assert_eq!(select_text(&mut state, from, to), "b9");

        // Dragging past the edge doesn't reach text that is out of view
        state.h_offset = 0;
        let line = &state.wrapped[row - 1];
        let edge = state.selection_pos_clamped(row, 79).unwrap().1;
        assert_eq!(line.col_at_char(edge), state.content_width());
    }

    #[test]
    fn a_held_button_stops_the_sideways_scroll() {
        let mut state = make_state(&[], &wide_table(), None);
        handle_event(&mut state, mouse_down(4, 10));
        handle_event(&mut state, mouse(MouseEventKind::ScrollRight, 4, 10));
        assert_eq!(state.h_offset, 0);
        handle_event(&mut state, mouse_up(4, 10));
        handle_event(&mut state, mouse(MouseEventKind::ScrollRight, 4, 10));
        assert_eq!(state.h_offset, H_WHEEL_STEP as usize);
    }

    #[test]
    fn search_scrolls_sideways_to_the_match() {
        let mut state = make_state(&[], &wide_table(), None);
        let search = |state: &mut ViewerState, text: &str| {
            key(state, KeyCode::Char('/'));
            for c in text.chars() {
                key(state, KeyCode::Char(c));
            }
            key(state, KeyCode::Enter);
            screen_text(state).concat()
        };
        assert!(search(&mut state, "b9").contains("b9"));
        assert!(state.h_offset > 0);
        assert!(search(&mut state, "b0").contains("b0"));
    }

    #[test]
    fn slides_scroll_sideways_and_start_at_the_left() {
        let mut state = make_state(&[], &format!("{0}\n---\n\n{0}", wide_table()), None);
        state.slide_mode = true;
        state.rebuild();
        key(&mut state, KeyCode::Char('>'));
        assert_eq!(
            (state.current_slide, state.h_offset),
            (0, H_KEY_STEP as usize)
        );
        key(&mut state, KeyCode::Right);
        assert_eq!((state.current_slide, state.h_offset), (1, 0));
    }
}
