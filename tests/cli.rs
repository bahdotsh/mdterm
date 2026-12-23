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
