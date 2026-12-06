use std::io::ErrorKind;
use std::process::{Command, Stdio};

fn check_missing_settings(interpreter: &str, args: &[&str], optional: bool) {
    for (url, expected) in [
        (None, "Set MISTL_FIRST_RUN_BASE_URL"),
        (
            Some("http://127.0.0.1:11434/v1"),
            "Set MISTL_FIRST_RUN_MODEL",
        ),
    ] {
        let mut command = Command::new(interpreter);
        command
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(args)
            .stdin(Stdio::null())
            .env_remove("MISTL_FIRST_RUN_BASE_URL")
            .env_remove("MISTL_FIRST_RUN_MODEL")
            .env_remove("MISTL_FIRST_RUN_API_KEY");
        if let Some(url) = url {
            command.env("MISTL_FIRST_RUN_BASE_URL", url);
        }
        let output = match command.output() {
            Ok(output) => output,
            Err(error) if optional && error.kind() == ErrorKind::NotFound => return,
            Err(error) => panic!("start {interpreter}: {error}"),
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{interpreter} accepted missing settings"
        );
        assert!(
            output.stdout.is_empty(),
            "{interpreter} began the walkthrough"
        );
        assert!(stderr.contains(expected), "{interpreter}: {stderr}");
    }
}

#[cfg(unix)]
#[test]
fn sh_requires_an_endpoint_and_model_before_starting() {
    check_missing_settings("sh", &["scripts/first-run.sh"], false);
}

#[test]
fn powershell_requires_an_endpoint_and_model_before_starting() {
    check_missing_settings(
        "pwsh",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-File",
            "scripts/first-run.ps1",
        ],
        true,
    );
}
