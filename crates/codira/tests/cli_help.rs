use std::process::Command;

fn codira_bin() -> &'static str {
    env!("CARGO_BIN_EXE_codira")
}

#[test]
fn top_level_help_flags_and_subcommand_succeed() {
    for arg in ["--help", "-h", "help"] {
        let output = Command::new(codira_bin())
            .arg(arg)
            .output()
            .expect("failed to execute codira binary");
        assert!(
            output.status.success(),
            "`codira {arg}` exited with {:?}; stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("Usage:") && stdout.contains("build"),
            "`codira {arg}` did not print expected usage/subcommands:\n{stdout}"
        );
    }
}
