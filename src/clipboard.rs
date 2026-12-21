//! Copy text to the clipboard from a terminal program.

use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// How long a clipboard program may take before the terminal is relied on instead.
const TOOL_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Copied {
    /// A clipboard program took the text.
    Clipboard,
    /// Only the terminal was asked to copy it. Not all terminals do, and none of them answers.
    Terminal,
}

/// Copy `text`, both through `tty` (OSC 52, which also works over SSH) and with the clipboard
/// program of the desktop, since some terminals ignore OSC 52.
pub fn copy<W: Write>(text: &[u8], tty: &mut W) -> io::Result<Copied> {
    write!(tty, "\x1b]52;c;{}\x07", base64(text))?;
    tty.flush()?;

    let is_set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let mut tools: Vec<(&str, &[&str])> = Vec::new();
    if is_set("WAYLAND_DISPLAY") {
        tools.push(("wl-copy", &["--type", "text/plain"]));
    }
    if is_set("DISPLAY") {
        tools.push(("xclip", &["-selection", "clipboard"]));
        tools.push(("xsel", &["--clipboard", "--input"]));
    }
    let copied = tools
        .iter()
        .any(|(program, args)| run_tool(program, args, text));
    Ok(if copied {
        Copied::Clipboard
    } else {
        Copied::Terminal
    })
}

/// The clipboard programs read all text, then leave a child behind that serves it.
fn run_tool(program: &str, args: &[&str], text: &[u8]) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    // A path fits in the pipe, so this does not block. Dropping the pipe ends the input.
    let written = child
        .stdin
        .take()
        .is_some_and(|mut pipe| pipe.write_all(text).is_ok());
    let started = Instant::now();
    while started.elapsed() < TOOL_TIMEOUT {
        match child.try_wait() {
            Ok(Some(status)) => return written && status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(_) => return false,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group =
            chunk.iter().fold(0u32, |acc, &b| (acc << 8) | u32::from(b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(group >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64() {
        for (text, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("/etc/å", "L2V0Yy/DpQ=="),
        ] {
            assert_eq!(base64(text.as_bytes()), expected, "{text}");
        }
    }
}
