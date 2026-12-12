use std::io::Write;

use base64::Engine as _;

/// Encodes `text` as an OSC 52 terminal clipboard escape sequence (`\x1b]52;c;<b64>\x07`).
pub fn encode_osc52(text: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{b64}\x07")
}

/// Result of attempting to copy text to the system or terminal clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardResult {
    /// Native OS clipboard tool (`pbcopy`/`wl-copy`/`xclip`) exited cleanly.
    NativeCopied,
    /// Native clipboard unavailable or failed; OSC 52 escape sequence was sent to the TTY.
    Osc52Sent,
    /// Neither native clipboard nor TTY OSC 52 succeeded.
    Failed,
}

/// Combines native clipboard and OSC 52 transport outcomes into a [`ClipboardResult`].
pub fn resolve_clipboard_result(native_ok: bool, osc52_ok: bool) -> ClipboardResult {
    if native_ok {
        ClipboardResult::NativeCopied
    } else if osc52_ok {
        ClipboardResult::Osc52Sent
    } else {
        ClipboardResult::Failed
    }
}

/// Formats an honest user-facing status message for a clipboard copy outcome.
pub fn format_clipboard_status(res: ClipboardResult, detail: impl AsRef<str>) -> String {
    let detail = detail.as_ref();
    match res {
        ClipboardResult::NativeCopied => format!("Copied {detail}"),
        ClipboardResult::Osc52Sent => format!("Sent via terminal OSC52 (unconfirmed): {detail}"),
        ClipboardResult::Failed => {
            format!("Clipboard copy failed (no clipboard tool/TTY); use :w to export ({detail})")
        }
    }
}

const MAX_OSC52_BYTES: usize = 75_000;

fn terminal_osc52(text: &str, tmux: bool, screen: bool) -> String {
    let payload = encode_osc52(text);
    if tmux {
        format!("\x1bPtmux;\x1b{payload}\x1b\\")
    } else if screen {
        format!("\x1bP{payload}\x1b\\")
    } else {
        payload
    }
}

/// Writes an OSC 52 clipboard request to the controlling terminal.
pub fn copy_osc52(text: &str) -> bool {
    if text.len() > MAX_OSC52_BYTES {
        return false;
    }
    let present = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let payload = terminal_osc52(text, present("TMUX"), present("STY"));
    let Ok(mut terminal) = super::TtyOutput::open() else {
        return false;
    };
    terminal.write_all(payload.as_bytes()).is_ok() && terminal.flush().is_ok()
}

/// Copies text to the system clipboard, falling back to a terminal clipboard request.
pub fn copy_to_clipboard(text: &str) -> ClipboardResult {
    #[cfg(test)]
    {
        let _ = text;
        ClipboardResult::NativeCopied
    }
    #[cfg(not(test))]
    {
        let native_ok = try_native_clipboard(text);
        resolve_clipboard_result(native_ok, !native_ok && copy_osc52(text))
    }
}

#[cfg(not(test))]
fn try_native_clipboard(text: &str) -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    #[cfg(target_os = "macos")]
    {
        run_clipboard_cmd("pbcopy", &[], text, deadline)
    }
    #[cfg(target_os = "linux")]
    {
        run_clipboard_cmd("wl-copy", &[], text, deadline)
            || run_clipboard_cmd("xclip", &["-selection", "clipboard"], text, deadline)
            || run_clipboard_cmd("xsel", &["--clipboard", "--input"], text, deadline)
            || (std::env::var_os("WSL_INTEROP").is_some()
                && run_clipboard_cmd("clip.exe", &[], text, deadline))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = text;
        false
    }
}

#[cfg(any(test, target_os = "macos", target_os = "linux"))]
fn run_clipboard_cmd(prog: &str, args: &[&str], text: &str, deadline: std::time::Instant) -> bool {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    if Instant::now() >= deadline {
        return false;
    }
    let Ok(mut child) = Command::new(prog)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let (done, written) = std::sync::mpsc::sync_channel(1);
    if let Some(mut input) = child.stdin.take() {
        let bytes = text.as_bytes().to_vec();
        let _ = std::thread::Builder::new().spawn(move || {
            let result = input.write_all(&bytes);
            drop(input);
            let _ = done.send(result);
        });
    }
    let mut input_finished = false;
    while Instant::now() < deadline {
        if !input_finished {
            match written.try_recv() {
                Ok(Ok(())) => input_finished = true,
                Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        match child.try_wait() {
            Ok(Some(status)) if input_finished || !status.success() => {
                return input_finished && status.success();
            }
            Err(_) => break,
            _ => {}
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(5)),
        );
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_clipboard_wraps_multiplexer_payloads() {
        let payload = "\x1b]52;c;YWJj\x07";
        assert_eq!(terminal_osc52("abc", false, false), payload);
        assert_eq!(
            terminal_osc52("abc", true, false),
            format!("\x1bPtmux;\x1b{payload}\x1b\\")
        );
        assert_eq!(
            terminal_osc52("abc", false, true),
            format!("\x1bP{payload}\x1b\\")
        );
    }

    #[cfg(unix)]
    #[test]
    fn clipboard_timeout_includes_backpressure_on_the_input_pipe() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        assert!(!run_clipboard_cmd(
            "sh",
            &["-c", "exec sleep 3"],
            &"x".repeat(1024 * 1024),
            start + Duration::from_millis(80),
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
