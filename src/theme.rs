use crossterm::style::Color;

#[derive(Clone)]
pub struct Theme {
    // Main background / foreground
    pub bg: Color,
    pub fg: Color,

    // Frame / chrome
    pub border: Color,
    pub title: Color,
    pub position: Color,
    pub help_hint: Color,
    pub scrollbar_track: Color,
    pub scrollbar_thumb: Color,

    // Headings
    pub h1: Color,
    pub h2: Color,
    pub h3: Color,
    pub h4: Color,
    pub h5: Color,
    pub h6: Color,
    pub heading_separator: Color,

    // Code blocks
    pub code_bg: Color,
    pub code_border: Color,
    pub code_label: Color,
    pub syntect_theme: &'static str,

    // Inline code
    pub inline_code_fg: Color,
    pub inline_code_bg: Color,
    pub inline_code_tick: Color,

    // ==Highlighted== text
    pub highlight_bg: Color,

    // Labels such as `TODO:`, by kind
    pub label_fg: Color,
    pub label_todo_bg: Color,
    pub label_fixme_bg: Color,
    pub label_note_bg: Color,
    pub label_muted_bg: Color,

    // Marks what changed when a file is reloaded
    pub change_marker: Color,

    // Blockquote
    pub blockquote_bar: Color,

    // Links
    pub link: Color,
    pub link_url: Color,

    // Lists
    pub bullet: Color,
    pub task_done: Color,
    pub task_pending: Color,

    // Rules
    pub rule: Color,

    // Tables
    pub table_border: Color,
    pub table_header: Color,

    // Search
    pub search_prompt: Color,
    pub search_match_bg: Color,
    pub search_current_bg: Color,
    pub search_current_fg: Color,
    pub search_no_match: Color,

    // Mouse selection (blue-family, so a search hit inside a selection stays legible
    // against the amber search colors above)
    pub selection_bg: Color,
    pub selection_fg: Color,

    // Overlays (TOC, link picker, fuzzy search)
    pub overlay_bg: Color,
    pub overlay_border: Color,
    pub overlay_selected_bg: Color,
    pub overlay_selected_fg: Color,
    pub overlay_text: Color,
    pub overlay_muted: Color,

    // Images
    pub image_fg: Color,

    // Slide mode
    pub slide_indicator: Color,

    // Math
    pub math_fg: Color,

    // Line numbers
    pub line_number: Color,

    // JSON
    pub json_key: Color,
    pub json_string: Color,
    pub json_number: Color,
    pub json_bool: Color,
    pub json_null: Color,
    pub json_bracket: Color,
    pub json_path: Color,
    pub json_focus_bg: Color,
}

/// syntect themes that ship with `ThemeSet::load_defaults()`.
const SYNTECT_THEMES: &[&str] = &[
    "InspiredGitHub",
    "Solarized (dark)",
    "Solarized (light)",
    "base16-eighties.dark",
    "base16-mocha.dark",
    "base16-ocean.dark",
    "base16-ocean.light",
];

/// Generates the theme-file key lookup from a single list of color fields.
/// The exhaustive destructuring makes it a compile error to add a field to
/// `Theme` without listing it here.
macro_rules! color_fields {
    ($($field:ident),* $(,)?) => {
        impl Theme {
            fn color_mut(&mut self, key: &str) -> Option<&mut Color> {
                let Theme { syntect_theme: _, $($field),* } = self;
                match key {
                    $(stringify!($field) => Some($field),)*
                    _ => None,
                }
            }
        }
    };
}

color_fields!(
    bg,
    fg,
    border,
    title,
    position,
    help_hint,
    scrollbar_track,
    scrollbar_thumb,
    h1,
    h2,
    h3,
    h4,
    h5,
    h6,
    heading_separator,
    code_bg,
    code_border,
    code_label,
    inline_code_fg,
    inline_code_bg,
    inline_code_tick,
    highlight_bg,
    label_fg,
    label_todo_bg,
    label_fixme_bg,
    label_note_bg,
    label_muted_bg,
    change_marker,
    blockquote_bar,
    link,
    link_url,
    bullet,
    task_done,
    task_pending,
    rule,
    table_border,
    table_header,
    search_prompt,
    search_match_bg,
    search_current_bg,
    search_current_fg,
    search_no_match,
    selection_bg,
    selection_fg,
    overlay_bg,
    overlay_border,
    overlay_selected_bg,
    overlay_selected_fg,
    overlay_text,
    overlay_muted,
    image_fg,
    slide_indicator,
    math_fg,
    line_number,
    json_key,
    json_string,
    json_number,
    json_bool,
    json_null,
    json_bracket,
    json_path,
    json_focus_bg,
);

/// Parse a 6-digit hex color with an optional leading `#`.
pub(crate) fn parse_hex_color(value: &str) -> Option<Color> {
    let hex = value.strip_prefix('#').unwrap_or(value);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    let [_, r, g, b] = rgb.to_be_bytes();
    Some(Color::Rgb { r, g, b })
}

/// The WCAG contrast ratio of two RGB colors, from 1 to 21. Normal text needs
/// 4.5 to be readable.
pub(crate) fn contrast(a: Color, b: Color) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn luminance(color: Color) -> f64 {
    // Themes and labels only have RGB colors
    let Color::Rgb { r, g, b } = color else {
        return 0.0;
    };
    let [r, g, b] = [r, g, b].map(|channel| {
        let c = f64::from(channel) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            bg: Color::Rgb {
                r: 30,
                g: 30,
                b: 46,
            },
            fg: Color::Rgb {
                r: 205,
                g: 214,
                b: 244,
            },

            border: Color::Rgb {
                r: 68,
                g: 71,
                b: 90,
            },
            title: Color::Rgb {
                r: 147,
                g: 153,
                b: 178,
            },
            position: Color::Rgb {
                r: 108,
                g: 112,
                b: 134,
            },
            help_hint: Color::Rgb {
                r: 88,
                g: 91,
                b: 112,
            },
            scrollbar_track: Color::Rgb {
                r: 49,
                g: 50,
                b: 68,
            },
            scrollbar_thumb: Color::Rgb {
                r: 127,
                g: 132,
                b: 156,
            },

            h1: Color::Rgb {
                r: 205,
                g: 214,
                b: 244,
            },
            h2: Color::Rgb {
                r: 137,
                g: 180,
                b: 250,
            },
            h3: Color::Rgb {
                r: 203,
                g: 166,
                b: 247,
            },
            h4: Color::Rgb {
                r: 166,
                g: 227,
                b: 161,
            },
            h5: Color::Rgb {
                r: 249,
                g: 226,
                b: 175,
            },
            h6: Color::Rgb {
                r: 127,
                g: 132,
                b: 156,
            },
            heading_separator: Color::Rgb {
                r: 49,
                g: 50,
                b: 68,
            },

            code_bg: Color::Rgb {
                r: 30,
                g: 32,
                b: 42,
            },
            code_border: Color::Rgb {
                r: 68,
                g: 71,
                b: 90,
            },
            code_label: Color::Rgb {
                r: 108,
                g: 112,
                b: 134,
            },
            syntect_theme: "base16-ocean.dark",

            inline_code_fg: Color::Rgb {
                r: 242,
                g: 205,
                b: 147,
            },
            inline_code_bg: Color::Rgb {
                r: 40,
                g: 42,
                b: 54,
            },
            inline_code_tick: Color::Rgb {
                r: 68,
                g: 71,
                b: 90,
            },

            highlight_bg: Color::Rgb {
                r: 45,
                g: 85,
                b: 60,
            },

            label_fg: Color::Rgb {
                r: 30,
                g: 30,
                b: 46,
            },
            label_todo_bg: Color::Rgb {
                r: 249,
                g: 226,
                b: 175,
            },
            label_fixme_bg: Color::Rgb {
                r: 243,
                g: 139,
                b: 168,
            },
            label_note_bg: Color::Rgb {
                r: 137,
                g: 180,
                b: 250,
            },
            label_muted_bg: Color::Rgb {
                r: 147,
                g: 153,
                b: 178,
            },
            change_marker: Color::Rgb {
                r: 249,
                g: 226,
                b: 175,
            },

            blockquote_bar: Color::Rgb {
                r: 116,
                g: 143,
                b: 196,
            },

            link: Color::Rgb {
                r: 137,
                g: 180,
                b: 250,
            },
            link_url: Color::Rgb {
                r: 108,
                g: 112,
                b: 134,
            },

            bullet: Color::Rgb {
                r: 127,
                g: 132,
                b: 156,
            },
            task_done: Color::Rgb {
                r: 166,
                g: 227,
                b: 161,
            },
            task_pending: Color::Rgb {
                r: 108,
                g: 112,
                b: 134,
            },

            rule: Color::Rgb {
                r: 68,
                g: 71,
                b: 90,
            },

            table_border: Color::Rgb {
                r: 68,
                g: 71,
                b: 90,
            },
            table_header: Color::Rgb {
                r: 137,
                g: 180,
                b: 250,
            },

            search_prompt: Color::Rgb {
                r: 249,
                g: 226,
                b: 175,
            },
            search_match_bg: Color::Rgb {
                r: 100,
                g: 80,
                b: 0,
            },
            search_current_bg: Color::Rgb {
                r: 249,
                g: 226,
                b: 175,
            },
            search_current_fg: Color::Rgb {
                r: 24,
                g: 24,
                b: 37,
            },
            search_no_match: Color::Rgb {
                r: 243,
                g: 139,
                b: 168,
            },

            selection_bg: Color::Rgb {
                r: 54,
                g: 78,
                b: 126,
            },
            selection_fg: Color::Rgb {
                r: 205,
                g: 214,
                b: 244,
            },

            overlay_bg: Color::Rgb {
                r: 36,
                g: 39,
                b: 58,
            },
            overlay_border: Color::Rgb {
                r: 91,
                g: 96,
                b: 120,
            },
            overlay_selected_bg: Color::Rgb {
                r: 68,
                g: 71,
                b: 90,
            },
            overlay_selected_fg: Color::Rgb {
                r: 205,
                g: 214,
                b: 244,
            },
            overlay_text: Color::Rgb {
                r: 186,
                g: 194,
                b: 222,
            },
            overlay_muted: Color::Rgb {
                r: 108,
                g: 112,
                b: 134,
            },

            image_fg: Color::Rgb {
                r: 166,
                g: 227,
                b: 161,
            },
            slide_indicator: Color::Rgb {
                r: 249,
                g: 226,
                b: 175,
            },
            math_fg: Color::Rgb {
                r: 242,
                g: 205,
                b: 147,
            },
            line_number: Color::Rgb {
                r: 68,
                g: 71,
                b: 90,
            },

            json_key: Color::Rgb {
                r: 137,
                g: 180,
                b: 250,
            },
            json_string: Color::Rgb {
                r: 166,
                g: 227,
                b: 161,
            },
            json_number: Color::Rgb {
                r: 250,
                g: 179,
                b: 135,
            },
            json_bool: Color::Rgb {
                r: 249,
                g: 226,
                b: 175,
            },
            json_null: Color::Rgb {
                r: 108,
                g: 112,
                b: 134,
            },
            json_bracket: Color::Rgb {
                r: 127,
                g: 132,
                b: 156,
            },
            json_path: Color::Rgb {
                r: 203,
                g: 166,
                b: 247,
            },
            json_focus_bg: Color::Rgb {
                r: 40,
                g: 42,
                b: 54,
            },
        }
    }

    pub fn light() -> Self {
        Self {
            bg: Color::Rgb {
                r: 239,
                g: 241,
                b: 245,
            },
            fg: Color::Rgb {
                r: 76,
                g: 79,
                b: 105,
            },

            border: Color::Rgb {
                r: 172,
                g: 176,
                b: 190,
            },
            title: Color::Rgb {
                r: 92,
                g: 95,
                b: 119,
            },
            position: Color::Rgb {
                r: 108,
                g: 111,
                b: 133,
            },
            help_hint: Color::Rgb {
                r: 140,
                g: 143,
                b: 161,
            },
            scrollbar_track: Color::Rgb {
                r: 204,
                g: 208,
                b: 218,
            },
            scrollbar_thumb: Color::Rgb {
                r: 140,
                g: 143,
                b: 161,
            },

            h1: Color::Rgb {
                r: 32,
                g: 32,
                b: 42,
            },
            h2: Color::Rgb {
                r: 30,
                g: 102,
                b: 245,
            },
            h3: Color::Rgb {
                r: 136,
                g: 57,
                b: 239,
            },
            h4: Color::Rgb {
                r: 64,
                g: 160,
                b: 43,
            },
            h5: Color::Rgb {
                r: 223,
                g: 142,
                b: 29,
            },
            h6: Color::Rgb {
                r: 108,
                g: 111,
                b: 133,
            },
            heading_separator: Color::Rgb {
                r: 204,
                g: 208,
                b: 218,
            },

            code_bg: Color::Rgb {
                r: 239,
                g: 241,
                b: 245,
            },
            code_border: Color::Rgb {
                r: 188,
                g: 192,
                b: 204,
            },
            code_label: Color::Rgb {
                r: 124,
                g: 127,
                b: 147,
            },
            syntect_theme: "InspiredGitHub",

            inline_code_fg: Color::Rgb {
                r: 179,
                g: 82,
                b: 2,
            },
            inline_code_bg: Color::Rgb {
                r: 230,
                g: 233,
                b: 239,
            },
            inline_code_tick: Color::Rgb {
                r: 172,
                g: 176,
                b: 190,
            },

            highlight_bg: Color::Rgb {
                r: 200,
                g: 235,
                b: 195,
            },

            label_fg: Color::Rgb {
                r: 239,
                g: 241,
                b: 245,
            },
            label_todo_bg: Color::Rgb {
                r: 149,
                g: 95,
                b: 19,
            },
            label_fixme_bg: Color::Rgb {
                r: 210,
                g: 15,
                b: 57,
            },
            label_note_bg: Color::Rgb {
                r: 29,
                g: 98,
                b: 235,
            },
            label_muted_bg: Color::Rgb {
                r: 104,
                g: 107,
                b: 123,
            },
            change_marker: Color::Rgb {
                r: 149,
                g: 95,
                b: 19,
            },

            blockquote_bar: Color::Rgb {
                r: 30,
                g: 102,
                b: 245,
            },

            link: Color::Rgb {
                r: 30,
                g: 102,
                b: 245,
            },
            link_url: Color::Rgb {
                r: 140,
                g: 143,
                b: 161,
            },

            bullet: Color::Rgb {
                r: 108,
                g: 111,
                b: 133,
            },
            task_done: Color::Rgb {
                r: 64,
                g: 160,
                b: 43,
            },
            task_pending: Color::Rgb {
                r: 140,
                g: 143,
                b: 161,
            },

            rule: Color::Rgb {
                r: 188,
                g: 192,
                b: 204,
            },

            table_border: Color::Rgb {
                r: 188,
                g: 192,
                b: 204,
            },
            table_header: Color::Rgb {
                r: 30,
                g: 102,
                b: 245,
            },

            search_prompt: Color::Rgb {
                r: 223,
                g: 142,
                b: 29,
            },
            search_match_bg: Color::Rgb {
                r: 255,
                g: 235,
                b: 160,
            },
            search_current_bg: Color::Rgb {
                r: 253,
                g: 205,
                b: 54,
            },
            search_current_fg: Color::Rgb {
                r: 32,
                g: 32,
                b: 42,
            },
            search_no_match: Color::Rgb {
                r: 210,
                g: 15,
                b: 57,
            },

            selection_bg: Color::Rgb {
                r: 179,
                g: 202,
                b: 245,
            },
            selection_fg: Color::Rgb {
                r: 76,
                g: 79,
                b: 105,
            },

            overlay_bg: Color::Rgb {
                r: 230,
                g: 233,
                b: 239,
            },
            overlay_border: Color::Rgb {
                r: 172,
                g: 176,
                b: 190,
            },
            overlay_selected_bg: Color::Rgb {
                r: 188,
                g: 192,
                b: 204,
            },
            overlay_selected_fg: Color::Rgb {
                r: 76,
                g: 79,
                b: 105,
            },
            overlay_text: Color::Rgb {
                r: 76,
                g: 79,
                b: 105,
            },
            overlay_muted: Color::Rgb {
                r: 140,
                g: 143,
                b: 161,
            },

            image_fg: Color::Rgb {
                r: 64,
                g: 160,
                b: 43,
            },
            slide_indicator: Color::Rgb {
                r: 223,
                g: 142,
                b: 29,
            },
            math_fg: Color::Rgb {
                r: 179,
                g: 82,
                b: 2,
            },
            line_number: Color::Rgb {
                r: 172,
                g: 176,
                b: 190,
            },

            json_key: Color::Rgb {
                r: 30,
                g: 102,
                b: 245,
            },
            json_string: Color::Rgb {
                r: 64,
                g: 160,
                b: 43,
            },
            json_number: Color::Rgb {
                r: 254,
                g: 100,
                b: 11,
            },
            json_bool: Color::Rgb {
                r: 223,
                g: 142,
                b: 29,
            },
            json_null: Color::Rgb {
                r: 140,
                g: 143,
                b: 161,
            },
            json_bracket: Color::Rgb {
                r: 108,
                g: 111,
                b: 133,
            },
            json_path: Color::Rgb {
                r: 136,
                g: 57,
                b: 239,
            },
            json_focus_bg: Color::Rgb {
                r: 220,
                g: 224,
                b: 232,
            },
        }
    }

    /// Apply the contents of a theme file on top of this theme.
    ///
    /// Invalid entries keep the current value and are reported in the returned
    /// warnings, so one bad line never discards the rest of the file.
    pub fn with_overrides(mut self, contents: &str) -> (Self, Vec<String>) {
        let table = match contents.parse::<toml::Table>() {
            Ok(table) => table,
            Err(e) => return (self, vec![e.to_string().trim_end().to_string()]),
        };

        let mut warnings = Vec::new();
        for (key, value) in &table {
            if key == "syntect_theme" {
                match SYNTECT_THEMES.iter().find(|t| value.as_str() == Some(t)) {
                    Some(name) => self.syntect_theme = name,
                    None => warnings.push(format!(
                        "syntect_theme: unknown theme {value}, expected one of: {}",
                        SYNTECT_THEMES.join(", ")
                    )),
                }
            } else if let Some(color) = self.color_mut(key) {
                match value.as_str().and_then(parse_hex_color) {
                    Some(parsed) => *color = parsed,
                    None => warnings.push(format!(
                        "{key}: invalid color {value}, expected 6 hex digits like \"#1e1e2e\""
                    )),
                }
            } else {
                warnings.push(format!("unknown key {key:?}"));
            }
        }
        (self, warnings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Color = Color::Rgb { r: 255, g: 0, b: 0 };

    #[test]
    fn hex_colors_parse_with_and_without_hash() {
        let expected = Some(Color::Rgb {
            r: 0x1e,
            g: 0x2F,
            b: 0x3a,
        });
        assert_eq!(parse_hex_color("1e2F3a"), expected);
        assert_eq!(parse_hex_color("#1e2F3a"), expected);
    }

    #[test]
    fn malformed_hex_colors_are_rejected() {
        // "aé€" is six bytes but not sliceable at every byte offset.
        for value in [
            "", "#", "fff", "1234567", "zzzzzz", "+f+f+f", "##12345", "aé€",
        ] {
            assert_eq!(parse_hex_color(value), None, "{value:?}");
        }
    }

    #[test]
    fn overrides_replace_only_listed_fields() {
        let base = Theme::dark();
        let (theme, warnings) =
            Theme::dark().with_overrides("bg = \"#ff0000\"\nsyntect_theme = \"base16-mocha.dark\"");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(theme.bg, RED);
        assert_eq!(theme.syntect_theme, "base16-mocha.dark");
        assert_eq!(theme.fg, base.fg);
    }

    #[test]
    fn highlight_bg_can_be_overridden() {
        let (theme, warnings) = Theme::dark().with_overrides("highlight_bg = \"ff0000\"");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(theme.highlight_bg, RED);
    }

    #[test]
    fn bad_entries_warn_and_keep_the_rest() {
        let base = Theme::dark();
        let (theme, warnings) = Theme::dark().with_overrides(
            "bg = 0\nfg = \"zzzzzz\"\nheading1 = \"ffffff\"\nsyntect_theme = \"nope\"\nh1 = \"ff0000\"",
        );
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert_eq!(theme.bg, base.bg);
        assert_eq!(theme.fg, base.fg);
        assert_eq!(theme.syntect_theme, base.syntect_theme);
        assert_eq!(theme.h1, RED);
    }

    #[test]
    fn invalid_toml_warns_and_keeps_defaults() {
        let (theme, warnings) = Theme::light().with_overrides("bg = ");
        assert_eq!(warnings.len(), 1);
        assert_eq!(theme.bg, Theme::light().bg);
    }

    #[test]
    fn syntect_theme_names_match_bundled_set() {
        let set = syntect::highlighting::ThemeSet::load_defaults();
        let bundled: Vec<&str> = set.themes.keys().map(String::as_str).collect();
        assert_eq!(bundled, SYNTECT_THEMES);
    }

    fn assert_labels_are_readable(theme: &Theme, name: &str) {
        for (kind, bg) in [
            ("todo", theme.label_todo_bg),
            ("fixme", theme.label_fixme_bg),
            ("note", theme.label_note_bg),
            ("muted", theme.label_muted_bg),
        ] {
            let ratio = contrast(theme.label_fg, bg);
            assert!(ratio >= 4.5, "{name}: {kind} has a contrast of {ratio:.2}");
        }
    }

    #[test]
    fn labels_are_readable_in_the_built_in_themes() {
        assert_labels_are_readable(&Theme::dark(), "dark");
        assert_labels_are_readable(&Theme::light(), "light");
    }

    #[test]
    fn sample_themes_load_without_warnings() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("themes");
        let mut count = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let contents = std::fs::read_to_string(&path).unwrap();
            let (theme, warnings) = Theme::dark().with_overrides(&contents);
            assert!(warnings.is_empty(), "{}: {warnings:?}", path.display());
            assert_labels_are_readable(&theme, &path.display().to_string());
            count += 1;
        }
        assert!(count > 0);
    }
}
