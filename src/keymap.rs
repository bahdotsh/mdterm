//! Configurable key bindings.
//!
//! The viewer's key handlers match on the built-in keys. `KeyMap::translate()`
//! runs before them and turns a key from the `[keybindings]` table into the
//! built-in key for the same action, so the handlers don't know about the
//! configuration. Keys the configuration doesn't affect pass through as is.

use std::fmt;

use crossterm::event::{KeyCode, KeyModifiers};

/// What the viewer is doing, which decides the actions a key can stand for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Context {
    Normal,
    Json,
    Slides,
    Help,
    Toc,
    Links,
    Reminders,
    /// Keys are typed into an input field.
    Text,
}

/// Actions in the order of `BINDINGS`, which is indexed with them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    JsonToggle,
    JsonExpand,
    JsonCollapse,
    JsonExpandAll,
    JsonCollapseAll,
    JsonGraph,
    NextSlide,
    PrevSlide,
    ScrollDown,
    ScrollUp,
    ScrollLeft,
    ScrollRight,
    HalfPageDown,
    HalfPageUp,
    PageDown,
    PageUp,
    Top,
    Bottom,
    PrevHeading,
    NextHeading,
    PrevChange,
    NextChange,
    ClearChanges,
    NextFile,
    PrevFile,
    Back,
    Search,
    NextMatch,
    PrevMatch,
    Toc,
    Links,
    Reminders,
    FuzzyHeading,
    FilePicker,
    Help,
    CopyDocument,
    CopyCode,
    ToggleTheme,
    ToggleLineNumbers,
    ToggleMouse,
    Redraw,
    Quit,
}

#[derive(Clone, Copy, PartialEq)]
enum Group {
    Json,
    Slides,
    General,
}

struct Binding {
    action: Action,
    /// Name in the config file.
    name: &'static str,
    group: Group,
    /// Every key the handlers accept for this action. Hints show the first.
    defaults: &'static [Key],
    /// The key passed to the handlers. It must mean this action in every
    /// context where `is_active()` allows it.
    builtin: Key,
}

const fn key(code: KeyCode) -> Key {
    Key {
        code,
        mods: KeyModifiers::NONE,
    }
}

const fn ch(c: char) -> Key {
    key(KeyCode::Char(c))
}

const fn ctrl(c: char) -> Key {
    Key {
        code: KeyCode::Char(c),
        mods: KeyModifiers::CONTROL,
    }
}

const fn bind(
    action: Action,
    name: &'static str,
    group: Group,
    defaults: &'static [Key],
    builtin: Key,
) -> Binding {
    Binding {
        action,
        name,
        group,
        defaults,
        builtin,
    }
}

/// JSON and slide actions come first: they win a key they share with a general
/// action, as they do in the handlers.
#[rustfmt::skip]
static BINDINGS: &[Binding] = {
    use Action::*;
    use Group::{General, Json, Slides};
    &[
        bind(JsonToggle, "json_toggle", Json, &[key(KeyCode::Enter), ch(' ')], key(KeyCode::Enter)),
        bind(JsonExpand, "json_expand", Json, &[ch('l'), key(KeyCode::Right)], key(KeyCode::Right)),
        bind(JsonCollapse, "json_collapse", Json, &[ch('h'), key(KeyCode::Left)], key(KeyCode::Left)),
        bind(JsonExpandAll, "json_expand_all", Json, &[ch('L')], ch('L')),
        bind(JsonCollapseAll, "json_collapse_all", Json, &[ch('H')], ch('H')),
        bind(JsonGraph, "json_graph", Json, &[ch('D')], ch('D')),
        bind(NextSlide, "next_slide", Slides, &[key(KeyCode::Right), ch('l')], key(KeyCode::Right)),
        bind(PrevSlide, "prev_slide", Slides, &[key(KeyCode::Left), ch('h')], key(KeyCode::Left)),
        bind(ScrollDown, "scroll_down", General, &[ch('j'), key(KeyCode::Down)], key(KeyCode::Down)),
        bind(ScrollUp, "scroll_up", General, &[ch('k'), key(KeyCode::Up)], key(KeyCode::Up)),
        bind(ScrollLeft, "scroll_left", General, &[key(KeyCode::Left), ch('<')], ch('<')),
        bind(ScrollRight, "scroll_right", General, &[key(KeyCode::Right), ch('>')], ch('>')),
        bind(HalfPageDown, "half_page_down", General, &[ch('d'), ctrl('d')], ch('d')),
        bind(HalfPageUp, "half_page_up", General, &[ch('u'), ctrl('u')], ch('u')),
        bind(PageDown, "page_down", General, &[ch(' '), key(KeyCode::PageDown)], key(KeyCode::PageDown)),
        bind(PageUp, "page_up", General, &[ch('b'), key(KeyCode::PageUp)], key(KeyCode::PageUp)),
        bind(Top, "top", General, &[ch('g'), key(KeyCode::Home)], key(KeyCode::Home)),
        bind(Bottom, "bottom", General, &[ch('G'), key(KeyCode::End)], key(KeyCode::End)),
        bind(PrevHeading, "prev_heading", General, &[ch('[')], ch('[')),
        bind(NextHeading, "next_heading", General, &[ch(']')], ch(']')),
        bind(PrevChange, "prev_change", General, &[ch('{')], ch('{')),
        bind(NextChange, "next_change", General, &[ch('}')], ch('}')),
        bind(ClearChanges, "clear_changes", General, &[ch('x')], ch('x')),
        bind(NextFile, "next_file", General, &[key(KeyCode::Tab)], key(KeyCode::Tab)),
        bind(PrevFile, "prev_file", General, &[key(KeyCode::BackTab)], key(KeyCode::BackTab)),
        bind(Back, "back", General, &[key(KeyCode::Backspace)], key(KeyCode::Backspace)),
        bind(Search, "search", General, &[ch('/')], ch('/')),
        bind(NextMatch, "next_match", General, &[ch('n')], ch('n')),
        bind(PrevMatch, "prev_match", General, &[ch('N')], ch('N')),
        bind(Toc, "toc", General, &[ch('o')], ch('o')),
        bind(Links, "links", General, &[ch('f')], ch('f')),
        bind(Reminders, "reminders", General, &[ch('r')], ch('r')),
        bind(FuzzyHeading, "fuzzy_heading", General, &[ch(':')], ch(':')),
        bind(FilePicker, "file_picker", General, &[ch('p')], ch('p')),
        bind(Help, "help", General, &[ch('?'), ch('h'), ch('H'), key(KeyCode::F(1))], key(KeyCode::F(1))),
        bind(CopyDocument, "copy_document", General, &[ch('Y')], ch('Y')),
        bind(CopyCode, "copy_code", General, &[ch('c')], ch('c')),
        bind(ToggleTheme, "toggle_theme", General, &[ch('t')], ch('t')),
        bind(ToggleLineNumbers, "toggle_line_numbers", General, &[ch('l')], ch('l')),
        bind(ToggleMouse, "toggle_mouse", General, &[ch('m')], ch('m')),
        bind(Redraw, "redraw", General, &[ctrl('l')], ctrl('l')),
        bind(Quit, "quit", General, &[ch('q')], ch('q')),
    ]
};

fn is_active(binding: &Binding, ctx: Context) -> bool {
    use Action::*;
    let is_movement = matches!(
        binding.action,
        ScrollDown | ScrollUp | PageDown | PageUp | Top | Bottom
    );
    let everywhere = matches!(binding.action, Help | Redraw);
    match ctx {
        Context::Normal => binding.group == Group::General,
        // JSON has no code blocks to number, and the handlers use `l` to expand.
        Context::Json => binding.group != Group::Slides && binding.action != ToggleLineNumbers,
        Context::Slides => {
            binding.group == Group::Slides
                || is_movement
                || everywhere
                || matches!(
                    binding.action,
                    ScrollLeft
                        | ScrollRight
                        | PrevChange
                        | NextChange
                        | ClearChanges
                        | ToggleTheme
                        | FilePicker
                        | Quit
                )
        }
        Context::Help => is_movement || everywhere || binding.action == Quit,
        Context::Toc => is_movement || everywhere || matches!(binding.action, Quit | Toc),
        Context::Links => is_movement || everywhere,
        Context::Reminders => {
            is_movement || everywhere || matches!(binding.action, Quit | Reminders)
        }
        Context::Text => everywhere,
    }
}

// ── Keys ────────────────────────────────────────────────────────────────────

/// A key press, normalized so that a key from the config file and the event the
/// terminal sends for it compare equal.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Key {
    code: KeyCode,
    mods: KeyModifiers,
}

impl Key {
    fn new(mut code: KeyCode, mods: KeyModifiers) -> Self {
        let mut mods = mods & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        if code == KeyCode::BackTab {
            mods.remove(KeyModifiers::SHIFT);
        }
        if let KeyCode::Char(c) = code {
            // AltGr is reported as Ctrl+Alt on Windows and types a character.
            if mods.contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && !c.is_ascii_alphanumeric()
            {
                mods.remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
            }
            // The character already tells whether Shift was held, except with
            // Ctrl, where most terminals don't report it.
            if mods.contains(KeyModifiers::CONTROL) {
                code = KeyCode::Char(c.to_ascii_lowercase());
            }
            mods.remove(KeyModifiers::SHIFT);
        }
        Self { code, mods }
    }

    /// Parses notation like `n`, `G`, `ctrl+x`, `alt+enter` or `f5`.
    fn parse(text: &str) -> Result<Self, String> {
        let mut rest = text;
        let mut mods = KeyModifiers::NONE;
        // The rest must not be empty, so that `+` and `ctrl++` name the plus key.
        while let Some((prefix, tail)) = rest.split_once('+')
            && !tail.is_empty()
            && !prefix.is_empty()
        {
            mods |= match prefix.to_ascii_lowercase().as_str() {
                "ctrl" => KeyModifiers::CONTROL,
                "alt" => KeyModifiers::ALT,
                "shift" => KeyModifiers::SHIFT,
                _ => return Err(format!("unknown modifier {prefix:?} in key {text:?}")),
            };
            rest = tail;
        }

        let mut chars = rest.chars();
        let mut code = match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_control() => KeyCode::Char(c),
            _ => named_key(rest).ok_or_else(|| format!("unknown key {text:?}"))?,
        };

        if mods.contains(KeyModifiers::SHIFT) {
            match code {
                KeyCode::Char(_) if mods.contains(KeyModifiers::CONTROL) => {
                    return Err(format!(
                        "{text:?}: terminals don't report Shift together with Ctrl and a character"
                    ));
                }
                KeyCode::Char(c) if c.is_ascii_alphabetic() => {
                    code = KeyCode::Char(c.to_ascii_uppercase());
                }
                KeyCode::Char(_) => {
                    return Err(format!(
                        "{text:?}: write the character that Shift produces instead"
                    ));
                }
                KeyCode::Tab => code = KeyCode::BackTab,
                _ => {}
            }
        }

        let key = Key::new(code, mods);
        if key == ctrl('c') || key.code == KeyCode::Esc {
            return Err(format!("{text:?} is reserved and can't be rebound"));
        }
        if key.mods.contains(KeyModifiers::CONTROL) {
            let same = match key.code {
                KeyCode::Char('i') => "tab",
                KeyCode::Char('m') => "enter",
                KeyCode::Char('[') => "esc",
                _ => return Ok(key),
            };
            return Err(format!(
                "{text:?}: terminals send the same code as for {same:?}"
            ));
        }
        Ok(key)
    }

    /// Whether an input field needs this key for typing or for its own commands.
    fn is_text_input(self) -> bool {
        match self.code {
            KeyCode::Char('n' | 'p' | 'u') if self.mods == KeyModifiers::CONTROL => true,
            KeyCode::Char(_) => self.mods.is_empty(),
            KeyCode::F(n) => n == 5,
            _ => true,
        }
    }
}

fn named_key(name: &str) -> Option<KeyCode> {
    let name = name.to_ascii_lowercase();
    Some(match name.as_str() {
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "space" => KeyCode::Char(' '),
        "enter" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backspace" => KeyCode::Backspace,
        "delete" => KeyCode::Delete,
        "insert" => KeyCode::Insert,
        "esc" => KeyCode::Esc,
        _ => {
            let n = name.strip_prefix('f')?.parse().ok()?;
            if !(1..=12).contains(&n) {
                return None;
            }
            KeyCode::F(n)
        }
    })
}

/// The label shown in the help screen and in hints.
impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (modifier, label) in [
            (KeyModifiers::CONTROL, "Ctrl+"),
            (KeyModifiers::ALT, "Alt+"),
            (KeyModifiers::SHIFT, "Shift+"),
        ] {
            if self.mods.contains(modifier) {
                f.write_str(label)?;
            }
        }
        match self.code {
            KeyCode::Char(' ') => f.write_str("Space"),
            KeyCode::Char(c) => write!(f, "{c}"),
            KeyCode::F(n) => write!(f, "F{n}"),
            KeyCode::Up => f.write_str("↑"),
            KeyCode::Down => f.write_str("↓"),
            KeyCode::Left => f.write_str("←"),
            KeyCode::Right => f.write_str("→"),
            KeyCode::PageUp => f.write_str("PgUp"),
            KeyCode::PageDown => f.write_str("PgDn"),
            KeyCode::BackTab => f.write_str("Shift+Tab"),
            other => write!(f, "{other:?}"),
        }
    }
}

// ── Key map ─────────────────────────────────────────────────────────────────

pub struct KeyMap {
    /// Configured keys by action, or `None` where the defaults apply.
    overrides: Vec<Option<Vec<Key>>>,
}

impl Default for KeyMap {
    fn default() -> Self {
        Self {
            overrides: vec![None; BINDINGS.len()],
        }
    }
}

impl KeyMap {
    /// Builds the key map from the `[keybindings]` table. Also returns warnings
    /// for the entries that were ignored.
    pub fn from_config(table: &toml::Table) -> (Self, Vec<String>) {
        let mut map = Self::default();
        let mut warnings = Vec::new();

        for (name, value) in table {
            let Some(binding) = BINDINGS.iter().find(|b| b.name == name) else {
                warnings.push(format!("unknown action {name:?}"));
                continue;
            };
            let values = match value {
                toml::Value::Array(values) => values.as_slice(),
                value => std::slice::from_ref(value),
            };

            let mut keys: Vec<Key> = Vec::new();
            for value in values {
                let parsed = match value.as_str() {
                    Some(text) => Key::parse(text),
                    None => Err(format!("expected a key like \"ctrl+x\", found {value}")),
                };
                let result = parsed.and_then(|key| match map.configured(binding.group, key) {
                    Some(other) => Err(format!("{key} is already bound to {}", other.name)),
                    None => Ok(key),
                });
                match result {
                    Ok(key) if keys.contains(&key) => {}
                    Ok(key) => keys.push(key),
                    Err(e) => warnings.push(format!("{name}: {e}")),
                }
            }
            // An empty list disables the action, but a typo must not.
            if !keys.is_empty() || values.is_empty() {
                map.overrides[binding.action as usize] = Some(keys);
            }
        }
        (map, warnings)
    }

    /// The action in `group` that the configuration binds `key` to.
    fn configured(&self, group: Group, key: Key) -> Option<&'static Binding> {
        BINDINGS.iter().find(|b| {
            b.group == group
                && self
                    .overridden(b.action)
                    .is_some_and(|keys| keys.contains(&key))
        })
    }

    fn overridden(&self, action: Action) -> Option<&[Key]> {
        self.overrides[action as usize].as_deref()
    }

    /// Turns a key press into the one the handlers expect in `ctx`, or `None`
    /// if the configuration took the key away from its action.
    pub fn translate(
        &self,
        ctx: Context,
        code: KeyCode,
        mods: KeyModifiers,
    ) -> Option<(KeyCode, KeyModifiers)> {
        let key = Key::new(code, mods);
        let raw = Some((code, mods));
        let fixed = match ctx {
            Context::Text => key.is_text_input(),
            Context::Toc | Context::Links | Context::Reminders => key.code == KeyCode::Enter,
            _ => false,
        };
        if fixed || key.code == KeyCode::Esc {
            return raw;
        }

        let active = || BINDINGS.iter().filter(|b| is_active(b, ctx));
        if let Some(binding) = active().find(|b| {
            self.overridden(b.action)
                .is_some_and(|keys| keys.contains(&key))
        }) {
            return Some((binding.builtin.code, binding.builtin.mods));
        }

        // Most handlers ignore modifiers, so Ctrl+j also scrolls unless a
        // default asks for Ctrl itself.
        let mut owners: Vec<&Binding> = active().filter(|b| b.defaults.contains(&key)).collect();
        if owners.is_empty() {
            owners = active()
                .filter(|b| b.defaults.iter().any(|d| d.code == key.code))
                .collect();
        }
        match owners
            .iter()
            .position(|b| self.overridden(b.action).is_none())
        {
            Some(0) => raw,
            // The handlers would run the first owner, which has moved away.
            Some(i) => Some((owners[i].builtin.code, owners[i].builtin.mods)),
            None if owners.is_empty() => raw,
            None => None,
        }
    }

    /// The keys that run `action` in `ctx`.
    fn keys(&self, ctx: Context, action: Action) -> Vec<Key> {
        let runs_action = |key: Key| {
            let active = || BINDINGS.iter().filter(|b| is_active(b, ctx));
            let has = |keys: Option<&[Key]>| keys.is_some_and(|keys| keys.contains(&key));
            active()
                .find(|b| has(self.overridden(b.action)))
                .or_else(|| {
                    active()
                        .find(|b| self.overridden(b.action).is_none() && b.defaults.contains(&key))
                })
                .is_some_and(|b| b.action == action)
        };
        self.overridden(action)
            .unwrap_or(BINDINGS[action as usize].defaults)
            .iter()
            .copied()
            .filter(|&key| runs_action(key))
            .collect()
    }

    /// All keys for `action` outside of JSON and slides, like `j / ↓`.
    pub fn label(&self, action: Action) -> String {
        let labels = self.labels(Context::Normal, &[action]);
        if labels.is_empty() {
            return "(unbound)".to_string();
        }
        labels.join(" / ")
    }

    /// The labels of all keys that run one of `actions` in `ctx`.
    pub fn labels(&self, ctx: Context, actions: &[Action]) -> Vec<String> {
        actions
            .iter()
            .flat_map(|&action| self.keys(ctx, action))
            .map(|key| key.to_string())
            .collect()
    }

    /// A line of hints like ` j/k navigate · t theme `, with the first key of
    /// each action. Leaves out actions without a key.
    pub fn hint(&self, ctx: Context, items: &[(&[Action], &str)]) -> String {
        let parts: Vec<String> = items
            .iter()
            .filter_map(|(actions, text)| {
                let keys: Vec<String> = actions
                    .iter()
                    .filter_map(|&action| self.keys(ctx, action).first().map(Key::to_string))
                    .collect();
                (!keys.is_empty()).then(|| format!("{} {text}", keys.join("/")))
            })
            .collect();
        format!(" {} ", parts.join(" · "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: KeyModifiers = KeyModifiers::NONE;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const CONTEXTS: [Context; 8] = [
        Context::Normal,
        Context::Json,
        Context::Slides,
        Context::Help,
        Context::Toc,
        Context::Links,
        Context::Reminders,
        Context::Text,
    ];

    fn parse(config: &str) -> (KeyMap, Vec<String>) {
        KeyMap::from_config(&config.parse().unwrap())
    }

    fn map(config: &str) -> KeyMap {
        let (map, warnings) = parse(config);
        assert!(warnings.is_empty(), "{warnings:?}");
        map
    }

    fn press(map: &KeyMap, ctx: Context, c: char) -> Option<KeyCode> {
        map.translate(ctx, KeyCode::Char(c), NONE).map(|k| k.0)
    }

    #[test]
    fn bindings_are_indexed_by_action() {
        for (i, binding) in BINDINGS.iter().enumerate() {
            assert_eq!(binding.action as usize, i, "{}", binding.name);
            assert!(
                binding.defaults.contains(&binding.builtin),
                "{}",
                binding.name
            );
        }
    }

    #[test]
    fn builtin_keys_mean_their_action_in_every_context() {
        for ctx in CONTEXTS {
            for binding in BINDINGS.iter().filter(|b| is_active(b, ctx)) {
                let owner = BINDINGS
                    .iter()
                    .find(|b| is_active(b, ctx) && b.defaults.contains(&binding.builtin));
                assert_eq!(owner.unwrap().action, binding.action, "{ctx:?}");
            }
        }
    }

    #[test]
    fn key_notation() {
        for (text, code, mods) in [
            ("n", KeyCode::Char('n'), NONE),
            ("G", KeyCode::Char('G'), NONE),
            ("shift+g", KeyCode::Char('G'), NONE),
            ("é", KeyCode::Char('é'), NONE),
            ("+", KeyCode::Char('+'), NONE),
            ("ctrl++", KeyCode::Char('+'), CTRL),
            ("ctrl+x", KeyCode::Char('x'), CTRL),
            ("Ctrl+X", KeyCode::Char('x'), CTRL),
            ("alt+enter", KeyCode::Enter, KeyModifiers::ALT),
            ("Shift+Tab", KeyCode::BackTab, NONE),
            ("shift+up", KeyCode::Up, KeyModifiers::SHIFT),
            ("space", KeyCode::Char(' '), NONE),
            ("PageDown", KeyCode::PageDown, NONE),
            ("f12", KeyCode::F(12), NONE),
        ] {
            assert_eq!(Key::parse(text), Ok(Key { code, mods }), "{text}");
        }
    }

    #[test]
    fn bad_keys_are_rejected() {
        for text in [
            "",
            "nn",
            "ctrl+",
            "hyper+x",
            "f0",
            "f13",
            "f99999",
            "\t",
            "shift+1",
            "ctrl+shift+x",
            "ctrl+c",
            "esc",
            "ctrl+i",
            "ctrl+m",
            "ctrl+[",
        ] {
            assert!(Key::parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn events_match_the_notation() {
        for (text, code, mods) in [
            ("G", KeyCode::Char('G'), KeyModifiers::SHIFT),
            ("shift+tab", KeyCode::BackTab, KeyModifiers::SHIFT),
            ("@", KeyCode::Char('@'), CTRL | KeyModifiers::ALT),
        ] {
            assert_eq!(Key::parse(text), Ok(Key::new(code, mods)), "{text}");
        }
    }

    #[test]
    fn defaults_pass_through() {
        let map = KeyMap::default();
        for ctx in CONTEXTS {
            for c in ' '..='~' {
                for mods in [NONE, CTRL, KeyModifiers::ALT] {
                    let key = (KeyCode::Char(c), mods);
                    assert_eq!(
                        map.translate(ctx, key.0, key.1),
                        Some(key),
                        "{ctx:?} {key:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_binding_replaces_the_defaults_and_takes_the_key() {
        let map = map("scroll_down = \"n\"\nscroll_up = [\"e\", \"up\"]");
        for ctx in [
            Context::Normal,
            Context::Json,
            Context::Slides,
            Context::Toc,
        ] {
            assert_eq!(press(&map, ctx, 'n'), Some(KeyCode::Down), "{ctx:?}");
            assert_eq!(press(&map, ctx, 'e'), Some(KeyCode::Up), "{ctx:?}");
            assert_eq!(press(&map, ctx, 'j'), None, "{ctx:?}");
            assert_eq!(map.translate(ctx, KeyCode::Down, NONE), None);
            assert_eq!(map.translate(ctx, KeyCode::Char('j'), CTRL), None);
            assert!(map.translate(ctx, KeyCode::Up, NONE).is_some());
        }
        assert_eq!(map.label(Action::ScrollUp), "e / ↑");
        assert_eq!(map.label(Action::NextMatch), "(unbound)");
    }

    #[test]
    fn text_input_is_never_rebound() {
        let map = map("help = [\"x\", \"f2\", \"backspace\", \"ctrl+n\"]\nredraw = \"ctrl+r\"");
        for c in ['x', '?', 'h', 'j'] {
            assert_eq!(press(&map, Context::Text, c), Some(KeyCode::Char(c)));
        }
        let text = |code, mods| map.translate(Context::Text, code, mods);
        assert_eq!(
            text(KeyCode::Backspace, NONE),
            Some((KeyCode::Backspace, NONE))
        );
        assert_eq!(
            text(KeyCode::Char('n'), CTRL),
            Some((KeyCode::Char('n'), CTRL))
        );
        assert_eq!(text(KeyCode::F(2), NONE), Some((KeyCode::F(1), NONE)));
        assert_eq!(text(KeyCode::F(1), NONE), None);
        assert_eq!(
            text(KeyCode::Char('r'), CTRL),
            Some((KeyCode::Char('l'), CTRL))
        );
        assert_eq!(text(KeyCode::Char('l'), CTRL), None);
    }

    #[test]
    fn shared_default_goes_to_the_next_action() {
        // Space toggles JSON nodes, and pages down once that has moved.
        let map = map("json_toggle = \"x\"\ntoggle_line_numbers = \"i\"");
        assert_eq!(press(&map, Context::Json, ' '), Some(KeyCode::PageDown));
        assert_eq!(press(&map, Context::Json, 'x'), Some(KeyCode::Enter));
        // The handlers would take `l` as "expand" here.
        assert_eq!(press(&map, Context::Json, 'i'), Some(KeyCode::Char('i')));
        assert_eq!(press(&map, Context::Normal, 'i'), Some(KeyCode::Char('l')));
        assert_eq!(press(&map, Context::Slides, 'l'), Some(KeyCode::Char('l')));
    }

    #[test]
    fn arrows_scroll_sideways_unless_they_change_slides() {
        let right = |map: &KeyMap, ctx| map.translate(ctx, KeyCode::Right, NONE).unwrap().0;
        let default = KeyMap::default();
        assert_eq!(
            default.labels(Context::Slides, &[Action::ScrollRight]),
            [">"]
        );
        assert_eq!(right(&default, Context::Slides), KeyCode::Right);
        let map = map("next_slide = \"x\"");
        assert_eq!(right(&map, Context::Slides), KeyCode::Char('>'));
    }

    #[test]
    fn enter_and_esc_keep_working_in_overlays() {
        let map = map("scroll_down = \"enter\"");
        let enter = |ctx| map.translate(ctx, KeyCode::Enter, NONE).unwrap().0;
        assert_eq!(enter(Context::Normal), KeyCode::Down);
        assert_eq!(enter(Context::Toc), KeyCode::Enter);
        assert_eq!(enter(Context::Links), KeyCode::Enter);
    }

    #[test]
    fn bad_entries_warn_and_keep_the_defaults() {
        let (map, warnings) = parse(
            "scroll_down = \"nope\"\nscroll_up = 3\nfly = \"x\"\ntop = [\"a\", \"bad\"]\nquit = []",
        );
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert_eq!(map.label(Action::ScrollDown), "j / ↓");
        assert_eq!(map.label(Action::ScrollUp), "k / ↑");
        assert_eq!(map.label(Action::Top), "a");
        assert_eq!(press(&map, Context::Normal, 'q'), None);
    }

    #[test]
    fn one_key_cannot_have_two_actions_in_a_group() {
        let (_, warnings) = parse("scroll_down = \"n\"\nscroll_up = \"n\"");
        assert_eq!(warnings, ["scroll_up: n is already bound to scroll_down"]);
        map("help = \"x\"\njson_collapse = \"x\"\nprev_slide = \"x\"");
    }

    #[test]
    fn hints_follow_the_configuration() {
        let items: &[(&[Action], &str)] = &[
            (&[Action::ScrollDown, Action::ScrollUp], "navigate"),
            (&[Action::Links], "links"),
        ];
        let hint = |map: KeyMap| map.hint(Context::Normal, items);
        assert_eq!(hint(KeyMap::default()), " j/k navigate · f links ");
        assert_eq!(hint(map("scroll_down = \"f\"")), " f/k navigate ");
    }
}
