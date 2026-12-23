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
    /// Theme file names (without `.toml`) overriding the built-in themes.
    pub theme_dark: Option<String>,
    pub theme_light: Option<String>,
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
            theme_dark: None,
            theme_light: None,
        }
    }
}

impl Config {
    pub fn load() -> Self {
        if let Some(path) = config_path()
            && let Ok(contents) = fs::read_to_string(&path)
            && let Ok(config) = toml::from_str(&contents)
        {
            return config;
        }
        Config::default()
    }
}

fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(dirs::config_dir)?;
    Some(base.join("mdterm"))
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
