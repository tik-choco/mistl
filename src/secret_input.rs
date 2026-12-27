//! Passphrases that stay out of the command line, and so out of the shell
//! history and process list: a hidden prompt, or standard input on request.

use anyhow::{Context, Result, bail};
use std::io::{BufRead, IsTerminal, Read, Write};

/// Longest passphrase accepted from standard input.
const MAX_STDIN: u64 = 64 * 1024;

/// The passphrase given as an argument (unchanged, whatever it is), read from
/// standard input, or typed at a hidden prompt (twice if `confirm`). Fails
/// instead of waiting when there is nobody to prompt.
pub fn passphrase(argument: Option<String>, from_stdin: bool, confirm: bool) -> Result<String> {
    if let Some(passphrase) = argument {
        return Ok(passphrase);
    }
    let stdin = std::io::stdin();
    if from_stdin {
        if stdin.is_terminal() {
            bail!(
                "--passphrase-stdin needs piped or redirected input; leave it out to type the passphrase at a hidden prompt"
            );
        }
        return from_reader(stdin.lock());
    }
    // The prompt goes to stderr: stdout carries only the command's result.
    if !stdin.is_terminal() || !std::io::stderr().is_terminal() {
        bail!(
            "no passphrase given and no terminal to ask on; pass it on standard input with --passphrase-stdin"
        );
    }
    let _hidden = HiddenInput::start().context("could not hide the passphrase input")?;
    let passphrase = prompt("Passphrase: ")?;
    if confirm && prompt("Repeat passphrase: ")? != passphrase {
        bail!("the passphrases do not match");
    }
    Ok(passphrase)
}

/// All of `reader` as one line. The final line break is not part of it.
fn from_reader(reader: impl Read) -> Result<String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_STDIN + 1)
        .read_to_end(&mut bytes)
        .context("could not read the passphrase from standard input")?;
    if bytes.len() as u64 > MAX_STDIN {
        bail!("the passphrase on standard input is too long");
    }
    let Ok(text) = String::from_utf8(bytes) else {
        bail!("the passphrase on standard input is not UTF-8 text");
    };
    // Windows shells may put a byte order mark in front of piped text.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let text = text.strip_suffix('\n').unwrap_or(text);
    let text = text.strip_suffix('\r').unwrap_or(text);
    if text.is_empty() {
        bail!("the passphrase on standard input is empty");
    }
    if text.contains(['\n', '\r']) {
        bail!("the passphrase on standard input has more than one line");
    }
    Ok(text.to_owned())
}

fn prompt(label: &str) -> Result<String> {
    let mut stderr = std::io::stderr();
    write!(stderr, "{label}")?;
    stderr.flush()?;
    let line = typed_line(&mut std::io::stdin().lock());
    // The line break the user typed was hidden as well.
    writeln!(stderr)?;
    line
}

/// One line typed at the terminal. Ctrl+C arrives as a character on Unix (see
/// [`HiddenInput`]) and cancels, as does the end of input.
fn typed_line(input: &mut impl BufRead) -> Result<String> {
    let mut line = Vec::new();
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            bail!("cancelled");
        }
        let end = available.iter().position(|b| matches!(b, b'\n' | 0x03));
        let ended_by = end.map(|at| available[at]);
        line.extend_from_slice(&available[..end.unwrap_or(available.len())]);
        let used = end.map_or(available.len(), |at| at + 1);
        input.consume(used);
        match ended_by {
            Some(b'\n') => break,
            Some(_) => bail!("cancelled"),
            None => {}
        }
    }
    let Ok(line) = String::from_utf8(line) else {
        bail!("the passphrase is not UTF-8 text");
    };
    let line = line.strip_suffix('\r').unwrap_or(&line);
    if line.is_empty() {
        bail!("the passphrase is empty");
    }
    // Arrow keys and the like. Nobody can see that they became part of it.
    if line.contains(char::is_control) {
        bail!("the passphrase contains a control character (an arrow key or Tab?)");
    }
    Ok(line.to_owned())
}

/// Turns off the terminal's echo until dropped. Line editing stays with the
/// terminal.
#[cfg(unix)]
struct HiddenInput(libc::termios);

#[cfg(unix)]
impl HiddenInput {
    fn start() -> std::io::Result<Self> {
        let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `original` is valid for writes and initialized on success.
        let original = unsafe {
            if libc::tcgetattr(libc::STDIN_FILENO, original.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            original.assume_init()
        };
        let mut hidden = original;
        // Without signals, Ctrl+C cannot end the process and leave the echo
        // off. It ends the line instead, and `typed_line` cancels.
        hidden.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ISIG);
        hidden.c_lflag |= libc::ICANON;
        hidden.c_iflag |= libc::ICRNL;
        hidden.c_cc[libc::VEOL] = 0x03;
        set_terminal(&hidden)?;
        Ok(Self(original))
    }
}

#[cfg(unix)]
impl Drop for HiddenInput {
    fn drop(&mut self) {
        let _ = set_terminal(&self.0);
    }
}

/// Also discards input that was typed but not read yet.
#[cfg(unix)]
fn set_terminal(settings: &libc::termios) -> std::io::Result<()> {
    // SAFETY: `settings` is a complete termios obtained from tcgetattr.
    match unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, settings) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(windows)]
struct HiddenInput {
    console: windows_sys::Win32::Foundation::HANDLE,
    original: u32,
}

#[cfg(windows)]
impl HiddenInput {
    fn start() -> std::io::Result<Self> {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, GetConsoleMode,
            GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
        };
        let mut original = 0;
        // SAFETY: plain console calls on this process's own standard input.
        unsafe {
            let console = GetStdHandle(STD_INPUT_HANDLE);
            if GetConsoleMode(console, &mut original) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let hidden =
                (original | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT) & !ENABLE_ECHO_INPUT;
            if SetConsoleMode(console, hidden) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self { console, original })
        }
    }
}

#[cfg(windows)]
impl Drop for HiddenInput {
    fn drop(&mut self) {
        // SAFETY: restores the mode read from the same console handle.
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleMode(self.console, self.original);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_argument_is_used_unchanged() {
        for value in ["dummy phrase", "", " a\nb "] {
            assert_eq!(passphrase(Some(value.into()), false, true).unwrap(), value);
        }
    }

    #[test]
    fn standard_input_is_one_line_without_its_final_break() {
        for (input, expected) in [
            ("dummy", "dummy"),
            ("dummy\n", "dummy"),
            ("dummy\r\n", "dummy"),
            ("\u{feff}dummy\r\n", "dummy"),
            (" ダミー 合言葉 \n", " ダミー 合言葉 "),
        ] {
            assert_eq!(from_reader(input.as_bytes()).unwrap(), expected);
        }
        for (input, reason) in [
            (&b""[..], "empty"),
            (b"\r\n", "empty"),
            (b"one\ntwo\n", "more than one line"),
            (b"dummy\n\n", "more than one line"),
            (b"\xff\xfe", "not UTF-8"),
            (&[b'a'; MAX_STDIN as usize + 1], "too long"),
        ] {
            let error = from_reader(input).unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn typed_lines_are_read_one_at_a_time() {
        let mut input = &b"dummy one\r\ndummy two\n\n"[..];
        assert_eq!(typed_line(&mut input).unwrap(), "dummy one");
        assert_eq!(typed_line(&mut input).unwrap(), "dummy two");
        for (mut input, reason) in [
            (input, "empty"),
            (&b""[..], "cancelled"),
            (b"dum\x03", "cancelled"),
            (b"dum\x1b[Dmy\n", "control character"),
        ] {
            let error = typed_line(&mut input).unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
        }
    }
}
