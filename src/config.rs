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
    /// `false`, or a table of words. Checked by `LabelSet::from_config()`.
    pub labels: Option<toml::Value>,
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
            labels: None,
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
    find_config_dir(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        dirs::home_dir(),
        dirs::config_dir(),
    )
}

/// The first directory holding an mdterm config file, out of `$XDG_CONFIG_HOME`,
/// `~/.config` and the platform directory (`~/Library/Application Support` on
/// macOS). An empty or relative `$XDG_CONFIG_HOME` is ignored, as its spec asks;
/// it would otherwise pick up files from the current directory.
fn find_config_dir(
    xdg: Option<PathBuf>,
    home: Option<PathBuf>,
    platform: Option<PathBuf>,
) -> Option<PathBuf> {
    let xdg = xdg.filter(|dir| dir.is_absolute());
    let dot_config = home.map(|home| home.join(".config"));
    [xdg, dot_config, platform]
        .into_iter()
        .flatten()
        .map(|base| base.join("mdterm"))
        .find(|dir| dir.join("config.toml").exists())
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
    fn first_directory_with_a_config_file_is_used() {
        let root = std::env::temp_dir().join(format!("mdterm-config-{}", std::process::id()));
        let xdg = root.join("xdg");
        let platform = root.join("platform");
        let find = || {
            find_config_dir(
                Some(xdg.clone()),
                Some(root.clone()),
                Some(platform.clone()),
            )
        };

        // From the lowest to the highest priority
        let mut found = vec![find()];
        let mut expected = vec![None];
        for base in [&platform, &root.join(".config"), &xdg] {
            let dir = base.join("mdterm");
            fs::create_dir_all(&dir).unwrap();
            found.push(find());
            expected.push(expected.last().unwrap().clone());
            fs::write(dir.join("config.toml"), "").unwrap();
            found.push(find());
            expected.push(Some(dir));
        }
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(found, expected);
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
