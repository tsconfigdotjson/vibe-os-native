//! What a program in a session copies, put on this machine's clipboard (PRD:
//! How a click becomes a Terminal window). A program far from the screen
//! copies by writing OSC 52, which Terminal.app doesn't take, so `vibe attach`
//! takes it instead: writes only, never the query that would let a program
//! read the clipboard, and text only.

use std::ffi::OsString;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Names the program that's given what's copied, on its stdin, in place of
/// the default: `pbcopy` on a Mac, and nothing elsewhere. Empty for none.
const PROGRAM_ENV: &str = "VIBE_CLIPBOARD";

/// The longest OSC 52 held to be read, in bytes as they come (base64): past
/// it, the sequence goes on to the terminal as it is and nothing is copied.
pub(crate) const MAX_SEQUENCE: usize = 1 << 20;

/// What `sequence`, a whole OSC with its terminator, asks to copy: `None`
/// unless it's an OSC 52 with text to write to the clipboard. A query (`?`)
/// is none of ours; an empty one, which would clear the clipboard, is left
/// alone; and so is one for another selection alone, as X11's primary is,
/// which some programs write whenever anything is selected.
pub(crate) fn copied(sequence: &[u8]) -> Option<Vec<u8>> {
    let body = sequence.strip_prefix(b"\x1b]52;")?;
    let body = body
        .strip_suffix(b"\x07")
        .or_else(|| body.strip_suffix(b"\x1b\\"))?;
    // `Pc ; Pd`: which selections, none meaning the clipboard.
    let at = body.iter().position(|&b| b == b';')?;
    let (selections, data) = (&body[..at], &body[at + 1..]);
    if !selections.is_empty() && !selections.contains(&b'c') {
        return None;
    }
    if data == b"?" {
        return None;
    }
    let text = plain(&decode(data)?)?;
    (!text.is_empty()).then(|| text.into_bytes())
}

/// `bytes` as the text to paste: `None` unless it's UTF-8, and without the
/// control characters, an escape among them, that a terminal pasted into
/// would act on. Line ends and tabs stay.
fn plain(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    Some(
        text.chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect(),
    )
}

/// Whether `b` can be part of what an OSC 52 carries: base64, or the query.
pub(crate) fn is_data(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'?')
}

/// `data` from base64, padded or not: `None` if it isn't base64.
fn decode(data: &[u8]) -> Option<Vec<u8>> {
    let data = match data.iter().position(|&b| b == b'=') {
        Some(at) if data[at..].iter().all(|&b| b == b'=') && data.len() - at <= 2 => &data[..at],
        Some(_) => return None,
        None => data,
    };
    if data.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3 + 2);
    let (mut bits, mut have) = (0u32, 0u8);
    for &b in data {
        let six = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(six);
        have += 6;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    Some(out)
}

/// Whether this runs over SSH, where a hangup can be the network dropping,
/// and the clipboard here isn't the one the person typing is at: their own
/// terminal is given the sequence to take.
pub(crate) fn over_ssh() -> bool {
    ["SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// The program that takes a copy here, if there is one.
fn program() -> Option<OsString> {
    if over_ssh() {
        return None;
    }
    match std::env::var_os(PROGRAM_ENV) {
        Some(named) => (!named.is_empty()).then_some(named),
        None => cfg!(target_os = "macos").then(|| "/usr/bin/pbcopy".into()),
    }
}

/// How long [`Clipboard::finish`] gives a copy under way, and how long any
/// one copy may take: a clipboard program that has stopped is ended.
const PATIENCE: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Pending {
    /// The newest copy not yet made: one that came before it and hadn't been
    /// made is of no use to anyone now.
    next: Option<Vec<u8>>,
    /// A copy is being made.
    busy: bool,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    pending: Mutex<Pending>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// This machine's clipboard. Copies are made in order, off the thread that
/// shows the session, so a slow one never holds the screen up, and one
/// overtaken by a newer copy before it started is skipped.
pub(crate) struct Clipboard(Arc<Shared>);

impl Clipboard {
    /// The clipboard of whoever is at this terminal, or `None` where there
    /// isn't one to reach: off a Mac, or over SSH.
    pub(crate) fn here() -> Option<Clipboard> {
        let program = program()?;
        let shared = Arc::new(Shared::default());
        let theirs = shared.clone();
        std::thread::spawn(move || {
            loop {
                let mut pending = theirs.lock();
                pending.busy = false;
                theirs.changed.notify_all();
                let text = loop {
                    if let Some(text) = pending.next.take() {
                        break text;
                    }
                    if pending.closed {
                        return;
                    }
                    pending = theirs
                        .changed
                        .wait(pending)
                        .unwrap_or_else(|e| e.into_inner());
                };
                pending.busy = true;
                drop(pending);
                put(&program, &text);
            }
        });
        Some(Clipboard(shared))
    }

    pub(crate) fn copy(&self, text: Vec<u8>) {
        self.0.lock().next = Some(text);
        self.0.changed.notify_all();
    }

    /// Waits for the last copy to be made, but not for long: the last thing
    /// copied before a detach is still wanted, and a clipboard program that
    /// has stopped mustn't keep the terminal.
    pub(crate) fn finish(&self) {
        let deadline = Instant::now() + PATIENCE + Duration::from_millis(500);
        let mut pending = self.0.lock();
        pending.closed = true;
        self.0.changed.notify_all();
        while pending.busy || pending.next.is_some() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            pending = self
                .0
                .changed
                .wait_timeout(pending, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Gives `text` to `program`, which gets [`PATIENCE`] to take it. Best
/// effort: there's nowhere to say it failed but the screen the session is
/// drawn on.
fn put(program: &OsString, text: &[u8]) {
    let child = Command::new(program)
        // `pbcopy` reads its input in the locale's encoding, and what's
        // copied is UTF-8.
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return };
    let stdin = child.stdin.take();
    let child = Arc::new(Mutex::new(child));
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    // A program that isn't reading blocks the write, so the clock is kept
    // on another thread, which ends it.
    let (watched, finished) = (child.clone(), done.clone());
    let watch = std::thread::spawn(move || {
        let (flag, changed) = &*finished;
        let guard = flag.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = changed
            .wait_timeout_while(guard, PATIENCE, |done| !*done)
            .unwrap_or_else(|e| e.into_inner());
        if !*guard {
            let _ = end(&watched);
        }
    });
    if let Some(mut stdin) = stdin {
        let _ = stdin.write_all(text);
    }
    // Not held while waiting, so the watcher can end it.
    loop {
        let mut running = child.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(running.try_wait(), Ok(None)) {
            break;
        }
        drop(running);
        std::thread::sleep(Duration::from_millis(5));
    }
    *done.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
    done.1.notify_all();
    let _ = watch.join();
}

fn end(child: &Mutex<Child>) -> std::io::Result<()> {
    child.lock().unwrap_or_else(|e| e.into_inner()).kill()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_is_what_it_decodes_to() {
        assert_eq!(copied(b"\x1b]52;c;aGVsbG8=\x07").unwrap(), b"hello");
        assert_eq!(copied(b"\x1b]52;c;aGVsbG8\x1b\\").unwrap(), b"hello");
        // tmux names no selection, and others name several.
        assert_eq!(copied(b"\x1b]52;;aGk=\x07").unwrap(), b"hi");
        assert_eq!(copied(b"\x1b]52;pc;aGk=\x07").unwrap(), b"hi");
        assert_eq!(
            copied("\x1b]52;c;4pyTIGRvbmU=\x07".as_bytes()).unwrap(),
            "✓ done".as_bytes()
        );
    }

    #[test]
    fn nothing_else_is_copied() {
        // The clipboard is never read for a program, or cleared.
        assert_eq!(copied(b"\x1b]52;c;?\x07"), None);
        assert_eq!(copied(b"\x1b]52;c;\x07"), None);
        assert_eq!(copied(b"\x1b]52;c;not base64!\x07"), None);
        assert_eq!(copied(b"\x1b]52;c;aGk=aGk=\x07"), None);
        assert_eq!(copied(b"\x1b]52;c\x07"), None);
        assert_eq!(copied(b"\x1b]8;;https://x\x07"), None);
        assert_eq!(copied(b"\x1b]520;c;aGk=\x07"), None);
        // X11's primary selection alone isn't the clipboard.
        assert_eq!(copied(b"\x1b]52;p;aGk=\x07"), None);
        assert_eq!(copied(b"\x1b]52;s0;aGk=\x07"), None);
    }

    #[test]
    fn only_text_is_copied_and_nothing_a_terminal_would_act_on() {
        // "a\x1b[31m\r\nb\tc\x00\u{9b}d": the escape, the return, the NUL
        // and the C1 control go; the line end and the tab stay.
        assert_eq!(
            copied(b"\x1b]52;c;YRtbMzFtDQpiCWMAwptk\x07").unwrap(),
            b"a[31m\nb\tcd"
        );
        // Not UTF-8.
        assert_eq!(copied(b"\x1b]52;c;//79\x07"), None);
        // Nothing but controls is nothing.
        assert_eq!(copied(b"\x1b]52;c;Gxs=\x07"), None);
    }

    #[test]
    fn base64_of_every_length() {
        assert_eq!(decode(b"").unwrap(), b"");
        assert_eq!(decode(b"YQ==").unwrap(), b"a");
        assert_eq!(decode(b"YQ").unwrap(), b"a");
        assert_eq!(decode(b"YWI=").unwrap(), b"ab");
        assert_eq!(decode(b"YWJj").unwrap(), b"abc");
        assert_eq!(decode(b"+/+/").unwrap(), [0xfb, 0xff, 0xbf]);
        assert_eq!(decode(b"Y"), None);
        assert_eq!(decode(b"YQ==="), None);
    }
}
