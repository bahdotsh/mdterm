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
