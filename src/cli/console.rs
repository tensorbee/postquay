//! Terminal width and bounded, non-echoing input.

use std::io::{self, Read, Write};
use zeroize::Zeroizing;

pub(super) fn columns() -> Option<usize> {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .or_else(|| width().map(usize::from))
}

/// Keep tokens such as URLs and flags intact when fitting prose to a terminal.
pub(super) fn fit_terminal(text: &str) -> std::borrow::Cow<'_, str> {
    let Some(columns) = columns().filter(|columns| *columns < 72) else {
        return text.into();
    };
    let mut paragraphs: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.starts_with("     ")
            && let Some(paragraph) = paragraphs
                .last_mut()
                .filter(|line| line.starts_with("    "))
        {
            paragraph.push(' ');
            paragraph.push_str(line.trim());
        } else {
            let indent = (line.len() - line.trim_start().len()).min(4);
            paragraphs.push(format!("{:indent$}{}", "", line.trim()));
        }
    }
    let mut fitted = Vec::new();
    for paragraph in &paragraphs {
        let indent = paragraph.len() - paragraph.trim_start().len();
        let prefix = " ".repeat(indent);
        let mut row = prefix.clone();
        for word in paragraph.split_whitespace() {
            if row.len() > indent && row.chars().count() + word.chars().count() + 1 > columns {
                fitted.push(row);
                row = prefix.clone();
            }
            if row.len() > indent {
                row.push(' ');
            }
            row.push_str(word);
        }
        fitted.push(row.trim_end().to_owned());
    }
    let mut result = fitted.join("\n");
    if text.ends_with('\n') {
        result.push('\n');
    }
    result.into()
}

pub(super) fn read_line(limit: usize) -> io::Result<String> {
    read_hidden("Invitation (input is hidden): ", limit, true)
}

pub(super) fn read_password(limit: usize) -> io::Result<Zeroizing<String>> {
    read_hidden("Password (input is hidden): ", limit, false).map(Zeroizing::new)
}

fn read_hidden(prompt: &str, limit: usize, trim_leading: bool) -> io::Result<String> {
    let mut input = io::stdin().lock();
    let _mode = ConsoleMode::hidden()?;
    eprint!("{prompt}");
    io::stderr().flush()?;
    read_bounded(&mut input, limit, trim_leading)
}

fn read_bounded(input: &mut impl Read, limit: usize, trim_leading: bool) -> io::Result<String> {
    let mut bytes = Zeroizing::new(Vec::new());
    let mut overflow = false;
    loop {
        let mut byte = [0];
        input.read_exact(&mut byte)?;
        match byte[0] {
            b'\r' | b'\n' => break,
            3 | 4 | 27 => return Err(io::ErrorKind::Interrupted.into()),
            8 | 127 => while bytes.pop().is_some_and(|last| last & 0xc0 == 0x80) {},
            b' ' | b'\t' if trim_leading && bytes.is_empty() => {}
            byte if byte.is_ascii_control() => {}
            byte if bytes.len() < limit => bytes.push(byte),
            _ => overflow = true,
        }
    }
    if overflow {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    std::str::from_utf8(&bytes)
        .map(str::to_owned)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

#[cfg(unix)]
struct ConsoleMode(libc::termios);

#[cfg(unix)]
impl ConsoleMode {
    fn hidden() -> io::Result<Self> {
        // Initialised by tcgetattr on success. Use raw input so Ctrl-C and Esc
        // return through Drop and restore echo instead of killing the process.
        let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, original.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let original = unsafe { original.assume_init() };
        let mut hidden = original;
        unsafe { libc::cfmakeraw(&mut hidden) };
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &hidden) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(original))
    }
}

#[cfg(unix)]
impl Drop for ConsoleMode {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
    }
}

#[cfg(windows)]
struct ConsoleMode {
    handle: windows_sys::Win32::Foundation::HANDLE,
    mode: u32,
}

#[cfg(windows)]
impl ConsoleMode {
    fn hidden() -> io::Result<Self> {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, GetConsoleMode,
            GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
        };

        // The standard handle is borrowed for the duration of the prompt.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut mode = 0;
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let hidden = mode & !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT);
        if unsafe { SetConsoleMode(handle, hidden) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle, mode })
    }
}

#[cfg(windows)]
impl Drop for ConsoleMode {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::System::Console::SetConsoleMode(self.handle, self.mode) };
    }
}

#[cfg(unix)]
pub(super) fn width() -> Option<u16> {
    let mut size = std::mem::MaybeUninit::<libc::winsize>::uninit();
    // The terminal driver initializes size when the query succeeds.
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, size.as_mut_ptr()) } != 0 {
        return None;
    }
    Some(unsafe { size.assume_init() }.ws_col)
}

#[cfg(windows)]
pub(super) fn width() -> Option<u16> {
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    let mut info = std::mem::MaybeUninit::<CONSOLE_SCREEN_BUFFER_INFO>::uninit();
    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if unsafe { GetConsoleScreenBufferInfo(handle, info.as_mut_ptr()) } == 0 {
        return None;
    }
    let window = unsafe { info.assume_init() }.srWindow;
    u16::try_from(i32::from(window.Right) - i32::from(window.Left) + 1).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_and_bounds_one_line() {
        let mut input = "  abcé\u{7f}d\rNEXT".as_bytes();
        assert_eq!(read_bounded(&mut input, 8, true).unwrap(), "abcd");
        assert_eq!(input, b"NEXT");
        assert_eq!(
            read_bounded(&mut b"abcdef\n".as_slice(), 5, true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn cancel_does_not_return_partial_input() {
        for cancel in *b"\x03\x04\x1b" {
            assert_eq!(
                read_bounded(&mut [b'a', cancel].as_slice(), 5, true)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Interrupted
            );
        }
    }
}
