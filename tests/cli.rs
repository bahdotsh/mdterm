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
