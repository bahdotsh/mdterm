mod ansi;
mod config;
mod definition;
mod diagram;
mod diff;
mod export;
mod file_picker;
mod highlight;
mod image;
mod json;
mod keymap;
mod label;
mod markdown;
mod picker_overlay;
mod screen;
mod style;
mod theme;
mod viewer;

use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::{fs, process};

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "mdterm",
    version,
    about = "Terminal Markdown viewer with style",
    after_help = concat!(
        "Project: ", env!("CARGO_PKG_REPOSITORY"), "\n",
        "Issues:  ", env!("CARGO_PKG_REPOSITORY"), "/issues",
    )
)]
struct Cli {
    /// Markdown file(s) to view, or a directory to pick from
    files: Vec<String>,

    /// Theme: dark or light
    #[arg(long, short = 'T')]
    theme: Option<String>,

    /// Maximum display width (0 = terminal width)
    #[arg(long, short = 'w', visible_alias = "max-width", default_value = "0")]
    width: usize,

    /// Center the view when the terminal is wider than the display width
    #[arg(long, short = 'c', overrides_with = "no_center")]
    center: bool,

    /// Don't center the view, if the config file does
    #[arg(long, overrides_with = "center")]
    no_center: bool,

    /// Slide mode (horizontal rules become slide separators)
    #[arg(long, short = 's')]
    slides: bool,

    /// Deprecated: file watching is now always active
    #[arg(long, short = 'f', hide = true)]
    follow: bool,

    /// Show line numbers in code blocks
    #[arg(long, short = 'l')]
    line_numbers: bool,

    /// Export format instead of interactive view (html)
    #[arg(long)]
    export: Option<String>,

    /// Disable colors
    #[arg(long)]
    no_color: bool,

    /// Don't highlight labels such as TODO:
    #[arg(long)]
    no_labels: bool,
}

fn main() {
    let cli = Cli::parse();
    let config = config::Config::load();
    let stdout_is_terminal = io::stdout().is_terminal();
    let stdin_is_terminal = io::stdin().is_terminal();
    let interactive = stdout_is_terminal && !cli.no_color;

    // Determine theme
    let theme_name = cli.theme.as_deref().unwrap_or(&config.theme);
    let is_light = theme_name == "light";
    let initial_theme = load_theme(&config, is_light);

    let line_numbers = cli.line_numbers || config.line_numbers;
    let labels = if cli.no_labels {
        label::LabelSet::none()
    } else {
        let (labels, warnings) = label::LabelSet::from_config(config.labels.as_ref());
        for warning in warnings {
            eprintln!("Warning: labels: {warning}");
        }
        labels
    };
    let width = if cli.width > 0 {
        cli.width
    } else if config.width > 0 {
        config.width
    } else {
        0
    };

    // Read content: stdin, file(s), or prepare an interactive directory picker.
    let mut picker_root: Option<PathBuf> = None;
    let (content, filename, files) = if cli.files.is_empty() {
        if stdin_is_terminal {
            if interactive && cli.export.is_none() {
                let root = current_dir_or_exit();
                let filename = file_picker::display_path(&root);
                picker_root = Some(root);
                (String::new(), filename, Vec::new())
            } else {
                eprintln!("Usage: mdterm [OPTIONS] <FILE|DIRECTORY>...");
                eprintln!("       command | mdterm");
                eprintln!();
                eprintln!("Try 'mdterm --help' for more information.");
                process::exit(1);
            }
        } else {
            let content = read_stdin_or_exit();
            (content, "<stdin>".to_string(), Vec::new())
        }
    } else if let Some(dir) = cli.files.iter().find(|file| Path::new(file).is_dir()) {
        if cli.files.len() > 1 {
            eprintln!(
                "Error: '{}' is a directory; pass either files or a single directory",
                dir
            );
            process::exit(1);
        }
        if !interactive || cli.export.is_some() {
            eprintln!("Error: directory picker requires an interactive terminal");
            process::exit(1);
        }
        let root = PathBuf::from(dir);
        let filename = file_picker::display_path(&root);
        picker_root = Some(root);
        (String::new(), filename, Vec::new())
    } else {
        let path = &cli.files[0];
        let c = fs::read_to_string(path).unwrap_or_else(|e| {
            eprintln!("Error reading '{}': {}", path, e);
            process::exit(1);
        });
        (c, path.clone(), cli.files.clone())
    };

    let is_json = filename.ends_with(".json");

    // Export mode
    if let Some(ref fmt) = cli.export {
        match fmt.as_str() {
            "html" => {
                let w = if width > 0 { width } else { 80 };
                let options = markdown::RenderOptions {
                    labels,
                    ..Default::default()
                };
                export::to_html(&content, w, &initial_theme, &options, &filename);
            }
            _ => {
                eprintln!("Unknown export format '{}'. Supported: html", fmt);
                process::exit(1);
            }
        }
        return;
    }

    // Interactive or piped
    if interactive {
        let (keys, warnings) = keymap::KeyMap::from_config(&config.keybindings);
        for warning in warnings {
            eprintln!("Warning: keybindings: {warning}");
        }
        let opts = viewer::ViewerOptions {
            files,
            initial_content: content,
            filename,
            theme: initial_theme,
            alternate_theme: load_theme(&config, !is_light),
            slide_mode: cli.slides,
            line_numbers,
            labels,
            width_override: if width > 0 { Some(width) } else { None },
            center: cli.centered(&config),
            keys,
            picker_root,
        };
        if let Err(e) = viewer::run(opts) {
            eprintln!("Viewer error: {}", e);
            process::exit(1);
        }
    } else {
        let w = if width > 0 {
            width
        } else {
            crossterm::terminal::size()
                .map(|(c, _)| c as usize)
                .unwrap_or(80)
        };
        let (lines, _) = if is_json {
            match json::render(&content, w, &initial_theme) {
                Ok(result) => result,
                Err(e) => {
                    eprintln!("JSON parse error: {}", e);
                    process::exit(1);
                }
            }
        } else {
            let options = markdown::RenderOptions {
                line_numbers,
                labels,
                ..Default::default()
            };
            markdown::render(&content, w, &initial_theme, &options)
        };
        let wrapped = style::wrap_lines(&lines, w);
        if cli.no_color {
            viewer::print_lines_plain(&wrapped);
        } else {
            viewer::print_lines(&wrapped);
        }
    }
}

/// Build the light or dark theme, applying the user's theme file if configured.
/// Problems are reported on stderr and fall back to the built-in colors.
fn load_theme(config: &config::Config, light: bool) -> theme::Theme {
    let (base, name) = if light {
        (theme::Theme::light(), &config.theme_light)
    } else {
        (theme::Theme::dark(), &config.theme_dark)
    };
    let Some(name) = name else {
        return base;
    };
    let (theme, warnings) = match config::read_theme_file(name) {
        Ok(contents) => base.with_overrides(&contents),
        Err(e) => (base, vec![e]),
    };
    for warning in warnings {
        eprintln!("Warning: theme {name:?}: {warning}");
    }
    theme
}

fn read_stdin_or_exit() -> String {
    const MAX_STDIN_BYTES: u64 = 100 * 1024 * 1024; // 100 MB
    let mut buf = String::new();
    let n = io::stdin()
        .take(MAX_STDIN_BYTES + 1)
        .read_to_string(&mut buf)
        .unwrap_or_else(|e| {
            eprintln!("Error reading stdin: {}", e);
            process::exit(1);
        });
    if n as u64 > MAX_STDIN_BYTES {
        eprintln!("Error: stdin input exceeds 100 MB limit");
        process::exit(1);
    }
    buf
}

fn current_dir_or_exit() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|e| {
        eprintln!("Error reading current directory: {}", e);
        process::exit(1);
    })
}

impl Cli {
    /// Whether to center the view. The flags override the config file.
    fn centered(&self, config: &config::Config) -> bool {
        self.center || (config.center && !self.no_center)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn center_flags_override_the_config() {
        for (args, center, expected) in [
            (&["mdterm"][..], false, false),
            (&["mdterm"], true, true),
            (&["mdterm", "--center"], false, true),
            (&["mdterm", "--no-center"], true, false),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let config = config::Config {
                center,
                ..Default::default()
            };
            assert_eq!(cli.centered(&config), expected, "{args:?} {center}");
        }
    }

    #[test]
    fn last_center_flag_wins() {
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["mdterm"], args].concat()).unwrap();
            (cli.center, cli.no_center)
        };
        assert_eq!(parse(&[]), (false, false));
        assert_eq!(parse(&["-c"]), (true, false));
        assert_eq!(parse(&["--center", "--no-center"]), (false, true));
        assert_eq!(parse(&["--no-center", "--center"]), (true, false));
    }
}
