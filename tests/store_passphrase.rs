//! `store put-file` / `get-file` take the passphrase as an argument, on
//! standard input or at a hidden prompt, and all three are interchangeable.
//! One isolated daemon with external connections off, and made-up passphrases.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const PASSPHRASE: &str = "dummy ダミー phrase";
const CONTENT: &[u8] = b"made-up content\n";

struct Node(PathBuf);

impl Node {
    fn start() -> Self {
        let root = std::env::temp_dir().join(format!("mistl-pp-{}", uuid::Uuid::new_v4().simple()));
        let config = root.join("state/dev/passphrase/config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            "[ui]\nenabled = false\n[web]\nenabled = false\n[update]\nauto_check = false\n",
        )
        .unwrap();
        std::fs::write(root.join("file.txt"), CONTENT).unwrap();
        let node = Self(root);
        // Not a pipe: the daemon could keep it open.
        let started = node
            .command(&["daemon", "start"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(started.success());
        node
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mistl"));
        command
            .current_dir(&self.0)
            .args(["--instance", "passphrase", "--no-tray", "--state-dir"])
            .arg(self.0.join("state"))
            .args(args)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Output {
        let mut command = self.command(args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        if stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command.spawn().unwrap();
        if let Some(bytes) = stdin {
            // The command may already have refused and closed its end.
            let _ = child.stdin.take().unwrap().write_all(bytes);
        }
        child.wait_with_output().unwrap()
    }

    fn put(&self, args: &[&str], stdin: Option<&[u8]>) -> String {
        let output = self.run(&[&["store", "put-file", "file.txt"], args].concat(), stdin);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn get(&self, cid: &str, args: &[&str], stdin: Option<&[u8]>) {
        let get = ["store", "get-file", cid, "--output", "restored.txt"];
        let output = self.run(&[&get[..], args].concat(), stdin);
        assert!(output.status.success(), "{output:?}");
        self.take_restored();
    }

    fn take_restored(&self) {
        let restored = self.0.join("restored.txt");
        assert_eq!(std::fs::read(&restored).unwrap(), CONTENT);
        std::fs::remove_file(restored).unwrap();
    }

    fn refuses(&self, args: &[&str], stdin: Option<&[u8]>, code: i32, reason: &str) {
        let output = self.run(args, stdin);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {stderr}");
        assert!(stderr.contains(reason), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(!self.0.join("restored.txt").exists());
    }

    fn stored(&self) -> Vec<u8> {
        self.run(&["store", "--json", "ls"], None).stdout
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self
            .command(&["daemon", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // The daemon may write briefly after it was told to stop.
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
        }
        eprintln!("could not remove {}", self.0.display());
    }
}

#[test]
fn passphrase_sources_are_interchangeable_and_fail_clearly() {
    // Stable builds may register login autostart.
    if env!("MISTL_CHANNEL") != "dev" {
        return eprintln!("SKIPPED: needs a dev-channel build");
    }
    let node = Node::start();
    let line = format!("{PASSPHRASE}\r\n");
    let piped = Some(line.as_bytes());

    let by_argument = node.put(&[PASSPHRASE], None);
    node.get(&by_argument, &[PASSPHRASE], None);
    node.get(&by_argument, &["--passphrase-stdin"], piped);
    let by_stdin = node.put(&["--passphrase-stdin"], piped);
    node.get(&by_stdin, &[PASSPHRASE], None);

    let before = node.stored();
    let put = ["store", "put-file", "file.txt"];
    let get = ["store", "get-file", &by_stdin, "--output", "restored.txt"];
    for command in [&put[..], &get[..]] {
        node.refuses(command, None, 1, "--passphrase-stdin");
        // Piped input is never taken for a passphrase unless asked to.
        node.refuses(command, piped, 1, "no passphrase given");
        let from_stdin = [command, &["--passphrase-stdin"]].concat();
        node.refuses(&from_stdin, None, 1, "is empty");
        node.refuses(&from_stdin, Some(b"a\nb\n"), 1, "more than one line");
        // An empty argument still gets the daemon's answer, not a prompt.
        let empty = [command, &[""]].concat();
        node.refuses(&empty, None, 1, "passphrase is required");
        let both = [command, &["dummy", "--passphrase-stdin"]].concat();
        node.refuses(&both, piped, 2, "cannot be used with");
    }
    let wrong = [&get[..], &["--passphrase-stdin"]].concat();
    node.refuses(&wrong, Some(b"dummy wrong\n"), 1, "error:");
    assert_eq!(node.stored(), before);

    #[cfg(unix)]
    terminal::prompts(&node, &by_argument);
}

#[cfg(unix)]
mod terminal {
    use super::{Node, PASSPHRASE};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    pub fn prompts(node: &Node, by_argument: &str) {
        let put = ["store", "put-file", "file.txt"];
        let twice = [PASSPHRASE, "\n", PASSPHRASE, "\n"];

        // Only the result is on stdout, so `cid=$(mistl store put-file ...)` works.
        let (code, stdout, screen) = type_into(node, &put, &[&twice[..2], &twice[2..]]);
        assert_eq!(code, Some(0), "{screen}");
        assert!(screen.contains("Repeat passphrase: "), "{screen}");
        node.get(stdout.trim(), &[PASSPHRASE], None);

        let get = ["store", "get-file", by_argument, "--output", "restored.txt"];
        let (code, _, screen) = type_into(node, &get, &[&twice[..2]]);
        assert_eq!(code, Some(0), "{screen}");
        node.take_restored();

        let before = node.stored();
        for (typed, reason) in [
            (&[&["dummy\n"][..], &["other\n"][..]][..], "do not match"),
            (&[&["\n"][..]][..], "is empty"),
            (&[&["dummy\x03"][..]][..], "cancelled"),
            (&[&["\x04"][..]][..], "cancelled"),
        ] {
            let (code, stdout, screen) = type_into(node, &put, typed);
            assert_eq!(code, Some(1), "{screen}");
            assert!(screen.contains(reason) && stdout.is_empty(), "{screen}");
        }
        let from_stdin = [&put[..], &["--passphrase-stdin"]].concat();
        let (code, _, screen) = type_into(node, &from_stdin, &[]);
        assert_eq!(code, Some(1), "{screen}");
        assert!(screen.contains("needs piped"), "{screen}");
        assert_eq!(node.stored(), before);
    }

    /// Runs a command on a new pseudo-terminal and types one answer after each
    /// prompt. Checks that nothing typed is shown and the echo is back after.
    fn type_into(node: &Node, args: &[&str], answers: &[&[&str]]) -> (Option<i32>, String, String) {
        let (mut master, mut slave) = (0, 0);
        // SAFETY: both descriptors are out-parameters; the rest may be null.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: openpty just returned these, and nothing else owns them.
        let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let before = local_flags(&slave);
        assert_ne!(before & libc::ECHO, 0);

        let child = node
            .command(args)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::piped())
            .stderr(Stdio::from(slave.try_clone().unwrap()))
            .spawn()
            .unwrap();
        // SAFETY: plain fcntl on an open descriptor.
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        let mut screen = Vec::new();
        for (index, answer) in answers.iter().enumerate() {
            let deadline = Instant::now() + Duration::from_secs(60);
            while String::from_utf8_lossy(&screen)
                .to_lowercase()
                .matches("passphrase: ")
                .count()
                <= index
            {
                assert!(Instant::now() < deadline, "no prompt");
                std::thread::sleep(Duration::from_millis(20));
                let _ = master.read_to_end(&mut screen);
            }
            master.write_all(answer.concat().as_bytes()).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        let _ = master.read_to_end(&mut screen);
        let screen = String::from_utf8_lossy(&screen).into_owned();
        for typed in answers.iter().flat_map(|a| a.iter()) {
            let typed = typed.trim_matches(char::is_control);
            assert!(typed.is_empty() || !screen.contains(typed), "{screen}");
        }
        assert_eq!(local_flags(&slave), before, "the terminal was not restored");
        let stdout = String::from_utf8(output.stdout).unwrap();
        (output.status.code(), stdout, screen)
    }

    fn local_flags(terminal: &File) -> libc::tcflag_t {
        let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `settings` is initialized when tcgetattr succeeds.
        unsafe {
            assert_eq!(
                libc::tcgetattr(terminal.as_raw_fd(), settings.as_mut_ptr()),
                0
            );
            settings.assume_init().c_lflag
        }
    }
}
