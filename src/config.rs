use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
pub struct Config {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub line_numbers: bool,
    #[serde(default)]
    pub width: usize,
    /// Center the view when the terminal is wider than `width`.
    #[serde(default)]
    pub center: bool,
    /// Theme file names (without `.toml`) overriding the built-in themes.
    pub theme_dark: Option<String>,
    pub theme_light: Option<String>,
    /// Checked by `KeyMap::from_config()`, so that one bad entry doesn't discard
    /// the rest of the file.
    #[serde(default)]
    pub keybindings: toml::Table,
}

fn default_theme() -> String {
    "dark".to_string()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            line_numbers: false,
            width: 0,
            center: false,
            theme_dark: None,
            theme_light: None,
            keybindings: toml::Table::new(),
        }
    }
}

impl Config {
    pub fn load() -> Self {
        if let Some(path) = config_path()
            && let Ok(contents) = fs::read_to_string(&path)
        {
            match toml::from_str(&contents) {
                Ok(config) => return config,
                Err(e) => eprintln!(
                    "Warning: ignoring '{}': {}",
                    path.display(),
                    e.to_string().trim_end()
                ),
            }
        }
        Config::default()
    }
}

fn config_dir() -> Option<PathBuf> {
    resolve_config_dir(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        dirs::home_dir(),
        dirs::config_dir(),
    )
}

/// `$XDG_CONFIG_HOME` wins, then `~/.config` if it holds an mdterm config file,
/// then the platform directory (`~/Library/Application Support` on macOS).
fn resolve_config_dir(
    xdg: Option<PathBuf>,
    home: Option<PathBuf>,
    platform: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg {
        return Some(xdg.join("mdterm"));
    }
    if let Some(home) = home {
        let dir = home.join(".config").join("mdterm");
        if dir.join("config.toml").exists() {
            return Some(dir);
        }
    }
    Some(platform?.join("mdterm"))
}

fn config_path() -> Option<PathBuf> {
    Some(config_dir()?.join("config.toml"))
}

/// Read `themes/<name>.toml` from the mdterm config directory.
pub fn read_theme_file(name: &str) -> Result<String, String> {
    let dir = config_dir().ok_or("no config directory found")?;
    read_theme_from(&dir.join("themes"), name)
}

fn read_theme_from(dir: &Path, name: &str) -> Result<String, String> {
    if name.is_empty() || name.contains(['/', '\\', ':']) {
        return Err("expected a file name without a path or extension".to_string());
    }
    let path = dir.join(format!("{name}.toml"));
    fs::read_to_string(&path).map_err(|e| format!("cannot read '{}': {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("themes")
    }

    #[test]
    fn dot_config_is_used_only_when_it_has_a_config_file() {
        let home = std::env::temp_dir().join(format!("mdterm-config-{}", std::process::id()));
        let dot_config = home.join(".config").join("mdterm");
        let platform = home.join("platform");
        let resolve = |xdg: Option<PathBuf>| {
            resolve_config_dir(xdg, Some(home.clone()), Some(platform.clone()))
        };

        fs::create_dir_all(&dot_config).unwrap();
        let without_file = resolve(None);
        fs::write(dot_config.join("config.toml"), "").unwrap();
        let with_file = resolve(None);
        let with_xdg = resolve(Some(home.join("xdg")));
        fs::remove_dir_all(&home).unwrap();

        assert_eq!(without_file, Some(platform.join("mdterm")));
        assert_eq!(with_file, Some(dot_config));
        assert_eq!(with_xdg, Some(home.join("xdg").join("mdterm")));
    }

    #[test]
    fn theme_file_is_found_by_name() {
        assert!(read_theme_from(&samples(), "dracula").is_ok());
    }

    #[test]
    fn missing_theme_file_reports_its_path() {
        let err = read_theme_from(&samples(), "no-such-theme").unwrap_err();
        assert!(err.contains("no-such-theme.toml"), "{err}");
    }

    #[test]
    fn theme_names_cannot_be_paths() {
        for name in ["", "../themes/dracula", "..\\dracula", "C:dracula"] {
            let err = read_theme_from(&samples(), name).unwrap_err();
            assert!(err.contains("without a path"), "{name:?}: {err}");
        }
    }
}
