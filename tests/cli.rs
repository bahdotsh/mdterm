use std::process::Command;

#[test]
fn directory_cannot_be_mixed_with_other_arguments() {
    for args in [["src", "README.md"], ["README.md", "src"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_mdterm"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("'src' is a directory"), "{stderr}");
    }
}

#[test]
fn help_shows_project_links() {
    for flag in ["-h", "--help"] {
        let output = Command::new(env!("CARGO_BIN_EXE_mdterm"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let repo = env!("CARGO_PKG_REPOSITORY");
        assert!(stdout.contains(&format!("Project: {repo}\n")), "{stdout}");
        assert!(stdout.contains(&format!("{repo}/issues")), "{stdout}");
    }
}

#[test]
fn broken_config_file_is_reported() {
    let config = std::env::temp_dir().join(format!("mdterm-cli-{}", std::process::id()));
    std::fs::create_dir_all(config.join("mdterm")).unwrap();
    std::fs::write(
        config.join("mdterm/config.toml"),
        "[keybindings]\nscroll_down = \"n\"\nscroll_down = \"e\"\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_mdterm"))
        .arg("README.md")
        .env("XDG_CONFIG_HOME", &config)
        .output();
    std::fs::remove_dir_all(&config).unwrap();

    let output = output.unwrap();
    assert!(output.status.success());
    assert!(!output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("config.toml"), "{stderr}");
    assert!(stderr.contains("duplicate key"), "{stderr}");
}

#[test]
fn empty_xdg_config_home_does_not_read_the_current_directory() {
    let dir = std::env::temp_dir().join(format!("mdterm-cli-xdg-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("mdterm")).unwrap();
    std::fs::write(dir.join("mdterm/config.toml"), "not toml").unwrap();
    std::fs::write(dir.join("a.md"), "text").unwrap();
    let outputs = ["", "."].map(|xdg| {
        Command::new(env!("CARGO_BIN_EXE_mdterm"))
            .arg("a.md")
            .current_dir(&dir)
            .env("XDG_CONFIG_HOME", xdg)
            .output()
    });
    std::fs::remove_dir_all(&dir).unwrap();

    for output in outputs {
        let output = output.unwrap();
        assert!(output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("ignoring 'mdterm"), "{stderr}");
        assert!(!stderr.contains("ignoring './mdterm"), "{stderr}");
    }
}

/// Runs mdterm on a document with `TODO: a` in it and returns what it prints.
///
/// `name` is for the temporary directory, as tests run at the same time.
fn piped_label(name: &str, config: &str, args: &[&str]) -> (String, String) {
    let name = format!("mdterm-cli-labels-{}-{name}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir_all(dir.join("mdterm")).unwrap();
    std::fs::write(dir.join("mdterm/config.toml"), config).unwrap();
    std::fs::write(dir.join("a.md"), "TODO: a HACK: b").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_mdterm"))
        .args(args)
        .arg(dir.join("a.md"))
        .env("XDG_CONFIG_HOME", &dir)
        .output();
    std::fs::remove_dir_all(&dir).unwrap();

    let output = output.unwrap();
    assert!(output.status.success());
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn labels_are_colored_in_piped_output() {
    // The background of the `todo` kind in the dark theme
    let todo = "48;2;249;226;175";
    let (stdout, stderr) = piped_label("default", "", &[]);
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(stdout.matches(todo).count(), 1, "{stdout:?}");

    let (stdout, _) = piped_label("off", "", &["--no-labels"]);
    assert!(!stdout.contains(todo), "{stdout:?}");
    assert!(stdout.contains("TODO: a"), "{stdout:?}");
}

#[test]
fn labels_come_from_the_config_file() {
    let config = "[labels]\nTODO = false\nHACK = \"#010203\"\nBUG = \"loud\"\n";
    let (stdout, stderr) = piped_label("config", config, &["--theme", "dark"]);
    assert!(!stdout.contains("48;2;249;226;175"), "{stdout:?}");
    assert!(stdout.contains("48;2;1;2;3"), "{stdout:?}");
    assert!(stderr.contains("Warning: labels: BUG:"), "{stderr}");
}
