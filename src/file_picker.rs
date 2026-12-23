//! File picker model: background Markdown discovery, fuzzy matching and
//! selection state. Drawing lives in `picker_overlay.rs`.

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

/// Upper bound on listed files, so that a scan of `/` cannot eat all memory.
const MAX_ENTRIES: usize = 50_000;
/// Upper bound on visited directories, so that a scan of a huge tree with few
/// Markdown files ends too.
const MAX_DIRS: usize = 200_000;
/// How often the scan thread hands over what it has found so far.
const BATCH_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub path: PathBuf,
    /// Root-relative path that is safe to print to a terminal.
    pub display: String,
    /// `display`, normalized for matching. Precomputed because every keystroke
    /// scores every entry.
    key: Vec<char>,
}

impl FileEntry {
    fn new(root: &Path, path: PathBuf) -> Self {
        let display = display_path(path.strip_prefix(root).unwrap_or(&path));
        let key = normalize_for_match(&display);
        Self { path, display, key }
    }
}

#[derive(Clone, Debug)]
struct MatchEntry {
    entry_idx: usize,
    score: i64,
}

enum ScanEvent {
    Batch(Vec<FileEntry>),
    Done {
        truncated: bool,
        error: Option<String>,
    },
}

/// A running background scan. Dropping it tells the thread to stop.
#[derive(Debug)]
struct Scan {
    rx: Receiver<ScanEvent>,
    cancelled: Arc<AtomicBool>,
    /// Set on a rescan: results are collected here and swapped in at the end,
    /// so the list does not shift under the user while it is refreshed.
    replacement: Option<Vec<FileEntry>>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub struct FilePickerState {
    pub root: PathBuf,
    pub root_label: String,
    pub input: String,
    pub selected: usize,
    pub scroll: usize,
    entries: Vec<FileEntry>,
    matches: Vec<MatchEntry>,
    pub error: Option<String>,
    /// True if the last scan hit `MAX_ENTRIES` or `MAX_DIRS`.
    pub truncated: bool,
    /// `entries` is the result of a finished scan, not of an aborted one.
    complete: bool,
    scan: Option<Scan>,
    /// The user (or `select_path`) chose this row, so it must stay selected
    /// when newly found files are sorted in around it.
    pinned: bool,
    /// Path to select as soon as the scan finds it.
    pending_select: Option<PathBuf>,
}

impl FilePickerState {
    /// Creates the picker and starts scanning `root` in the background.
    pub fn new(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let root_label = display_path(&root);
        let mut state = Self {
            root,
            root_label,
            input: String::new(),
            selected: 0,
            scroll: 0,
            entries: Vec::new(),
            matches: Vec::new(),
            error: None,
            truncated: false,
            complete: false,
            scan: None,
            pinned: false,
            pending_select: None,
        };
        state.refresh();
        state
    }

    /// Rescans the root. A complete list stays usable until the scan is done.
    /// A partial one is dropped and streamed again, so that it cannot get stuck
    /// at whatever the aborted scan had found.
    pub fn refresh(&mut self) {
        let keep_list = self.complete && !self.entries.is_empty();
        if !keep_list {
            if self.pinned {
                self.pending_select = self.selected_path();
            }
            self.entries.clear();
            self.update_matches();
        }
        let (tx, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let root = self.root.clone();
        let flag = Arc::clone(&cancelled);
        std::thread::spawn(move || scan_markdown_files(&root, &tx, &flag, MAX_ENTRIES, MAX_DIRS));
        self.scan = Some(Scan {
            rx,
            cancelled,
            replacement: keep_list.then(Vec::new),
        });
    }

    /// Stops the running scan, if any. The next `refresh` starts over.
    pub fn cancel_scan(&mut self) {
        self.scan = None;
    }

    pub fn is_scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// Takes over whatever the scan thread has found. Returns true if anything
    /// visible changed.
    pub fn poll(&mut self) -> bool {
        let Some(mut scan) = self.scan.take() else {
            return false;
        };
        let selected = self.selected_path().filter(|_| self.pinned);
        let mut changed = false;
        let mut finished = false;
        loop {
            match scan.rx.try_recv() {
                Ok(ScanEvent::Batch(batch)) => match scan.replacement.as_mut() {
                    Some(replacement) => replacement.extend(batch),
                    None => {
                        self.entries.extend(batch);
                        changed = true;
                    }
                },
                Ok(ScanEvent::Done { truncated, error }) => {
                    self.truncated = truncated;
                    self.error = error;
                    self.complete = true;
                    finished = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            if let Some(replacement) = scan.replacement.take() {
                self.entries = replacement;
            }
            changed = true;
        } else {
            self.scan = Some(scan);
        }
        if changed {
            self.update_matches();
            if let Some(path) = self.pending_select.take() {
                if !self.select_path(&path) && !self.is_scanning() {
                    self.pending_select = None;
                }
            } else if let Some(path) = selected {
                self.select_entry(&path);
            }
        }
        changed
    }

    pub fn push(&mut self, c: char) {
        self.input.push(c);
        self.input_changed();
    }

    pub fn backspace(&mut self) {
        self.input.pop();
        self.input_changed();
    }

    pub fn clear(&mut self) {
        self.input.clear();
        self.input_changed();
    }

    fn input_changed(&mut self) {
        self.selected = 0;
        self.scroll = 0;
        self.pinned = false;
        self.pending_select = None;
        self.update_matches();
    }

    pub fn move_up(&mut self, step: usize) {
        self.move_to(self.selected.saturating_sub(step));
    }

    pub fn move_down(&mut self, step: usize) {
        self.move_to(self.selected.saturating_add(step));
    }

    pub fn move_home(&mut self) {
        self.move_to(0);
    }

    pub fn move_end(&mut self) {
        self.move_to(usize::MAX);
    }

    fn move_to(&mut self, match_idx: usize) {
        self.selected = match_idx.min(self.match_count().saturating_sub(1));
        self.pinned = true;
        self.pending_select = None;
    }

    /// Adjusts the scroll position to a window of `visible` rows. Called before
    /// every draw, so resizes and new results cannot hide the selection.
    pub fn keep_selection_visible(&mut self, visible: usize) {
        let visible = visible.max(1);
        if self.selected >= self.scroll + visible {
            self.scroll = self.selected + 1 - visible;
        } else if self.selected < self.scroll {
            self.scroll = self.selected;
        }
        self.scroll = self.scroll.min(self.match_count().saturating_sub(visible));
    }

    /// Selects `path` now, or once the running scan finds it.
    pub fn select_path(&mut self, path: &Path) -> bool {
        let wanted = listed_path(path).unwrap_or_else(|_| path.to_path_buf());
        if self.select_entry(&wanted) {
            self.pending_select = None;
            true
        } else {
            self.pending_select = Some(wanted);
            false
        }
    }

    fn select_entry(&mut self, path: &Path) -> bool {
        let Some(match_idx) = self
            .matches
            .iter()
            .position(|m| self.entries[m.entry_idx].path == path)
        else {
            return false;
        };
        self.selected = match_idx;
        self.pinned = true;
        true
    }

    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    pub fn total_count(&self) -> usize {
        self.entries.len()
    }

    pub fn visible_entries(&self, visible: usize) -> impl Iterator<Item = &FileEntry> {
        self.matches
            .iter()
            .skip(self.scroll)
            .take(visible)
            .map(|m| &self.entries[m.entry_idx])
    }

    pub fn selected_path(&self) -> Option<PathBuf> {
        self.matches
            .get(self.selected)
            .map(|m| self.entries[m.entry_idx].path.clone())
    }

    fn update_matches(&mut self) {
        let query = normalize_for_match(self.input.trim());
        let browsing = query.is_empty();
        let entries = &self.entries;
        self.matches = entries
            .iter()
            .enumerate()
            .filter_map(|(entry_idx, entry)| {
                let score = if browsing {
                    // Files near the root first.
                    -(entry.key.iter().filter(|&&c| c == '/').count() as i64)
                } else {
                    fuzzy_score(&entry.key, &query)?
                };
                Some(MatchEntry { entry_idx, score })
            })
            .collect();
        // Best score first, then shorter paths (only if searching), then by name.
        let len = |entry: &FileEntry| if browsing { 0 } else { entry.key.len() };
        self.matches.sort_by(|a, b| {
            let (ea, eb) = (&entries[a.entry_idx], &entries[b.entry_idx]);
            (Reverse(a.score), len(ea))
                .cmp(&(Reverse(b.score), len(eb)))
                .then_with(|| ea.key.cmp(&eb.key))
                .then_with(|| ea.display.cmp(&eb.display))
        });

        let last = self.matches.len().saturating_sub(1);
        self.selected = self.selected.min(last);
        self.scroll = self.scroll.min(last);
    }

    /// Blocks until the running scan is finished.
    #[cfg(test)]
    pub fn wait_for_scan(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.is_scanning() {
            assert!(Instant::now() < deadline, "scan did not finish");
            self.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

// ── Discovery ───────────────────────────────────────────────────────────────

/// Walks `root` breadth-first, so files near the root show up first and are
/// the ones that remain if a limit is hit.
fn scan_markdown_files(
    root: &Path,
    tx: &Sender<ScanEvent>,
    cancelled: &AtomicBool,
    max_entries: usize,
    max_dirs: usize,
) {
    let mut batch = Vec::new();
    let mut found = 0;
    let mut dirs = 1;
    let mut last_sent = Instant::now();
    let mut error = None;
    let mut truncated = false;
    let mut queue = VecDeque::from([root.to_path_buf()]);

    'walk: while let Some(dir) = queue.pop_front() {
        let children = match fs::read_dir(&dir) {
            Ok(children) => children,
            Err(e) => {
                // An unreadable subdirectory is skipped, an unreadable root
                // means there is nothing to show at all.
                if dir == root {
                    error = Some(e.to_string());
                }
                continue;
            }
        };
        for child in children.flatten() {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            let Ok(file_type) = child.file_type() else {
                continue;
            };
            let path = child.path();
            if file_type.is_dir() {
                if !is_ignored_dir(&path) {
                    // Counted when queued, so this bounds the queue as well.
                    if dirs < max_dirs {
                        dirs += 1;
                        queue.push_back(path);
                    } else {
                        truncated = true;
                    }
                }
            } else if is_markdown_file(&path)
                // Symlinked files are listed. Symlinked directories are not
                // followed, they can form cycles.
                && (file_type.is_file() || (file_type.is_symlink() && path.is_file()))
            {
                if found == max_entries {
                    truncated = true;
                    break 'walk;
                }
                found += 1;
                batch.push(FileEntry::new(root, path));
            }
            if !batch.is_empty() && last_sent.elapsed() >= BATCH_INTERVAL {
                last_sent = Instant::now();
                if tx
                    .send(ScanEvent::Batch(std::mem::take(&mut batch)))
                    .is_err()
                {
                    return;
                }
            }
        }
    }
    let _ = tx.send(ScanEvent::Batch(batch));
    let _ = tx.send(ScanEvent::Done { truncated, error });
}

/// Directories that hold tool state, dependencies or build output.
fn is_ignored_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    match name {
        // Commonly holds hand-written docs (CONTRIBUTING.md, templates).
        ".github" => false,
        "node_modules" => true,
        // Only skip `target` if it is a build directory: Cargo tags those.
        "target" => path.join("CACHEDIR.TAG").exists(),
        _ => name.starts_with('.'),
    }
}

fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

// ── Fuzzy matching ──────────────────────────────────────────────────────────

/// Scores `query` as a subsequence of `text`; both must be normalized.
/// Returns `None` if it does not match.
fn fuzzy_score(text: &[char], query: &[char]) -> Option<i64> {
    let Some(first) = query.first() else {
        return Some(0);
    };

    let mut best: Option<i64> = None;
    for start in (0..text.len()).filter(|&i| text[i] == *first) {
        // If the rest of the query does not fit after this start, it does not
        // fit after a later one either.
        let Some(score) = score_from(text, query, start) else {
            break;
        };
        best = best.max(Some(score));
    }

    let basename_start = text.iter().rposition(|&c| c == '/').map_or(0, |i| i + 1);
    let contains = |haystack: &[char]| haystack.windows(query.len()).any(|w| w == query);
    let contains_bonus = if contains(text) { 5000 } else { 0 };
    let basename_bonus = if contains(&text[basename_start..]) {
        1500
    } else {
        0
    };
    best.map(|score| score + contains_bonus + basename_bonus)
}

/// Scores the match that starts at `start` and greedily takes the next
/// occurrence of each following query character.
fn score_from(text: &[char], query: &[char], start: usize) -> Option<i64> {
    let is_boundary = |idx: usize| idx == 0 || matches!(text[idx - 1], '/' | '-' | '_' | ' ');
    let mut contiguous_pairs = 0;
    let mut boundary_hits = i64::from(is_boundary(start));
    let mut last = start;
    for query_char in &query[1..] {
        let idx = last + 1 + text[last + 1..].iter().position(|c| c == query_char)?;
        contiguous_pairs += i64::from(idx == last + 1);
        boundary_hits += i64::from(is_boundary(idx));
        last = idx;
    }
    let span = last - start + 1;
    let gaps = span - query.len();

    Some(
        20_000 + contiguous_pairs * 80 + boundary_hits * 40
            - span as i64 * 35
            - gaps as i64 * 20
            - start as i64 * 3,
    )
}

fn normalize_for_match(value: &str) -> Vec<char> {
    value
        .chars()
        .map(|c| if c == '\\' { '/' } else { c })
        .flat_map(char::to_lowercase)
        .collect()
}

// ── Paths ───────────────────────────────────────────────────────────────────

/// Formats a path for display. The result must not be used to open the file:
/// invalid UTF-8 and control characters are replaced.
pub fn display_path(path: &Path) -> String {
    sanitize_for_terminal(&simplify_windows_path(&path.to_string_lossy()))
}

/// Resolves `path` to the spelling the scan lists it under. The root is
/// canonical and directory symlinks are not followed, but symlinked files are
/// listed under their own name, so a final symlink must stay unresolved.
pub fn listed_path(path: &Path) -> io::Result<PathBuf> {
    if path.is_symlink()
        && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
    {
        // The parent of a bare `link.md` is an empty path.
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        return Ok(parent.canonicalize()?.join(name));
    }
    path.canonicalize()
}

/// Returns the path as a string that still opens the same file, relative to
/// the working directory if possible. `None` if it is not valid UTF-8.
pub fn openable_path(path: &Path) -> Option<String> {
    let cwd = std::env::current_dir().and_then(|dir| dir.canonicalize());
    let path = cwd
        .ok()
        .and_then(|cwd| path.strip_prefix(cwd).ok())
        .unwrap_or(path);
    path.to_str().map(simplify_windows_path)
}

/// Replaces characters that a file name could use to control the terminal
/// (escape sequences) or to disguise itself (bidirectional overrides).
pub fn sanitize_for_terminal(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '\u{fffd}',
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

/// On Windows, uses forward slashes and drops the `\\?\` prefix added by
/// `canonicalize`. Elsewhere a backslash is an ordinary file name character.
fn simplify_windows_path(path: &str) -> String {
    if cfg!(windows) {
        strip_verbatim_prefix(path)
    } else {
        path.to_string()
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn strip_verbatim_prefix(path: &str) -> String {
    let path = path.replace('\\', "/");
    if let Some(rest) = path.strip_prefix("//?/UNC/") {
        format!("//{rest}")
    } else if let Some(rest) = path.strip_prefix("//?/") {
        rest.to_string()
    } else {
        path
    }
}

/// A temporary directory tree that is removed on drop.
#[cfg(test)]
pub struct TestTree(pub PathBuf);

#[cfg(test)]
impl TestTree {
    /// Creates each file with its own relative path as the content.
    pub fn new(files: &[&str]) -> Self {
        use std::sync::atomic::AtomicUsize;
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("mdterm-test-{}-{id}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
        Self(root)
    }
}

#[cfg(test)]
impl Drop for TestTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(text: &str, query: &str) -> Option<i64> {
        fuzzy_score(&normalize_for_match(text), &normalize_for_match(query))
    }

    fn scanned(root: &Path) -> FilePickerState {
        let mut picker = FilePickerState::new(root);
        picker.wait_for_scan();
        picker
    }

    fn listed(picker: &FilePickerState) -> Vec<&str> {
        picker
            .visible_entries(usize::MAX)
            .map(|entry| entry.display.as_str())
            .collect()
    }

    fn type_text(picker: &mut FilePickerState, text: &str) {
        text.chars().for_each(|c| picker.push(c));
    }

    #[test]
    fn fuzzy_score_matches_across_path_segments() {
        assert!(score("hello/world/a.md", "hellrlda.md").is_some());
    }

    #[test]
    fn fuzzy_score_rejects_non_subsequence() {
        assert!(score("hello/world/a.md", "haz").is_none());
        assert!(score("a.md", "a.md.long").is_none());
        assert!(score("", "a").is_none());
    }

    #[test]
    fn fuzzy_score_prefers_tighter_match() {
        assert!(score("hello/world/a.md", "world") > score("w/o/r/l/d.md", "world"));
    }

    #[test]
    fn root_file_ranks_above_nested_file_of_same_name() {
        let tree = TestTree::new(&["README.md", "docs/README.md"]);
        let mut picker = scanned(&tree.0);
        type_text(&mut picker, "readme");
        assert_eq!(listed(&picker), ["README.md", "docs/README.md"]);
    }

    #[test]
    fn scan_recurses_and_filters() {
        let tree = TestTree::new(&[
            "README.MD",
            "notes.markdown",
            "hello/world/a.md",
            "hello/world/b.txt",
            "target/doc.md",
            ".github/CONTRIBUTING.md",
            ".git/skipped.md",
            "node_modules/pkg/skipped.md",
            "crate/target/CACHEDIR.TAG",
            "crate/target/skipped.md",
        ]);
        assert_eq!(
            listed(&scanned(&tree.0)),
            [
                "notes.markdown",
                "README.MD",
                ".github/CONTRIBUTING.md",
                "target/doc.md",
                "hello/world/a.md",
            ]
        );
    }

    #[test]
    fn hidden_root_is_still_scanned() {
        let tree = TestTree::new(&[".notes/a.md"]);
        assert_eq!(listed(&scanned(&tree.0.join(".notes"))), ["a.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn scan_lists_symlinked_files_but_not_symlinked_dirs() {
        use std::os::unix::fs::symlink;
        let tree = TestTree::new(&["a.md"]);
        symlink(tree.0.join("a.md"), tree.0.join("link.md")).unwrap();
        symlink(&tree.0, tree.0.join("cycle")).unwrap();
        assert_eq!(listed(&scanned(&tree.0)), ["a.md", "link.md"]);
    }

    #[test]
    fn unreadable_root_reports_error() {
        let tree = TestTree::new(&[]);
        let picker = scanned(&tree.0.join("missing"));
        assert!(picker.error.is_some());
        assert_eq!(picker.selected_path(), None);
    }

    #[test]
    fn empty_directory_is_harmless() {
        let tree = TestTree::new(&[]);
        let mut picker = scanned(&tree.0);
        picker.move_down(1);
        picker.move_end();
        picker.move_up(1);
        picker.keep_selection_visible(5);
        assert_eq!((picker.selected, picker.scroll), (0, 0));
        assert_eq!(picker.selected_path(), None);
        assert!(picker.error.is_none());
    }

    #[test]
    fn selection_moves_are_clamped_and_kept_visible() {
        let tree = TestTree::new(&["1.md", "2.md", "3.md", "4.md", "5.md"]);
        let mut picker = scanned(&tree.0);
        picker.move_end();
        picker.keep_selection_visible(2);
        assert_eq!((picker.selected, picker.scroll), (4, 3));
        picker.move_up(3);
        picker.keep_selection_visible(2);
        assert_eq!((picker.selected, picker.scroll), (1, 1));
        picker.move_down(100);
        assert_eq!(picker.selected, 4);
        // A window that grew must not leave empty rows below the last entry.
        picker.keep_selection_visible(2);
        picker.keep_selection_visible(4);
        assert_eq!(picker.scroll, 1);
    }

    #[test]
    fn select_path_waits_for_the_scan() {
        let tree = TestTree::new(&["a.md", "b.md", "c.md"]);
        let mut picker = FilePickerState::new(&tree.0);
        let wanted = tree.0.join("c.md");
        picker.select_path(&wanted);
        picker.wait_for_scan();
        assert_eq!(picker.selected_path(), Some(wanted));
    }

    #[test]
    fn refresh_picks_up_new_files_and_keeps_the_selection() {
        let tree = TestTree::new(&["b.md", "c.md"]);
        let mut picker = scanned(&tree.0);
        picker.move_down(1);
        fs::write(tree.0.join("a.md"), "").unwrap();
        picker.refresh();
        assert_eq!(listed(&picker), ["b.md", "c.md"]);
        picker.wait_for_scan();
        assert_eq!(listed(&picker), ["a.md", "b.md", "c.md"]);
        assert_eq!(picker.selected_path(), Some(tree.0.join("c.md")));
    }

    #[test]
    fn refresh_after_an_aborted_scan_streams_again() {
        let tree = TestTree::new(&["a.md", "b.md"]);
        let mut picker = FilePickerState::new(&tree.0);
        // An aborted scan that had only found one file, which is selected.
        picker.cancel_scan();
        picker.entries = vec![FileEntry::new(&tree.0, tree.0.join("b.md"))];
        picker.update_matches();
        picker.move_home();

        picker.refresh();
        assert!(picker.scan.as_ref().unwrap().replacement.is_none());
        assert_eq!(picker.total_count(), 0);
        picker.wait_for_scan();
        assert_eq!(listed(&picker), ["a.md", "b.md"]);
        assert_eq!(picker.selected_path(), Some(tree.0.join("b.md")));

        // Aborting a rescan does not lose the complete list.
        picker.refresh();
        picker.cancel_scan();
        picker.refresh();
        assert!(picker.scan.as_ref().unwrap().replacement.is_some());
        assert_eq!(listed(&picker), ["a.md", "b.md"]);
    }

    /// Runs a scan with the given limits: number of files, and `truncated`.
    fn limited_scan(root: &Path, max_entries: usize, max_dirs: usize) -> (usize, bool) {
        let (tx, rx) = mpsc::channel();
        scan_markdown_files(root, &tx, &AtomicBool::new(false), max_entries, max_dirs);
        drop(tx);
        let mut found = 0;
        for event in rx {
            match event {
                ScanEvent::Batch(batch) => found += batch.len(),
                ScanEvent::Done { truncated, .. } => return (found, truncated),
            }
        }
        panic!("scan ended without a result");
    }

    #[test]
    fn scan_stops_at_its_limits() {
        let tree = TestTree::new(&["a.md", "x/b.md", "x/y/c.md"]);
        assert_eq!(limited_scan(&tree.0, 3, 3), (3, false));
        assert_eq!(limited_scan(&tree.0, 2, 3), (2, true));
        assert_eq!(limited_scan(&tree.0, 3, 2), (2, true));
    }

    #[test]
    fn dropping_the_picker_cancels_the_scan() {
        let tree = TestTree::new(&["a.md"]);
        let picker = FilePickerState::new(&tree.0);
        let cancelled = Arc::clone(&picker.scan.as_ref().unwrap().cancelled);
        drop(picker);
        assert!(cancelled.load(Ordering::Relaxed));
    }

    #[test]
    fn display_path_replaces_terminal_control_characters() {
        assert_eq!(
            display_path(Path::new("a\x1b]0;x\x07\n\u{9b}\u{202e}é.md")),
            "a\u{fffd}]0;x\u{fffd}\u{fffd}\u{fffd}\u{fffd}é.md"
        );
    }

    #[cfg(unix)]
    #[test]
    fn openable_path_is_exact_or_none() {
        use std::os::unix::ffi::OsStrExt;
        let exact = Path::new("/x/a\\b\n.md");
        assert_eq!(openable_path(exact).as_deref(), exact.to_str());
        let invalid = Path::new(std::ffi::OsStr::from_bytes(b"/x/\xff.md"));
        assert_eq!(openable_path(invalid), None);
    }

    #[test]
    fn openable_path_is_relative_to_the_working_directory() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(
            openable_path(&cwd.join("README.md")).as_deref(),
            Some("README.md")
        );
    }

    #[test]
    fn strips_windows_verbatim_prefix() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Users\me\file.md"),
            "C:/Users/me/file.md"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\server\share\file.md"),
            "//server/share/file.md"
        );
    }
}
