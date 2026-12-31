//! Raw mode of the terminal of the person, restored on every way out.

#[cfg(unix)]
mod system {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};
    use tokio::signal::unix::SignalKind;

    use rustix::termios::{LocalModes, OutputModes};

    pub struct RawMode(Termios);

    /// The modes of the terminal before any raw mode, to leave it so when a signal ends the
    /// process: the default action of a signal skips the drop of the guard.
    pub struct Cooked(Termios);

    impl Cooked {
        pub fn capture() -> io::Result<Self> {
            Ok(Self(tcgetattr(io::stdin())?))
        }

        /// Restores the terminal and ends the process by `kind`, one of SIGINT and SIGTERM.
        pub fn end_by(&self, kind: SignalKind) -> ! {
            let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
            let number = kind.as_raw_value();
            // `exec` resets a caught signal to its default action, so the status is that of the
            // signal. It returns only when there is no shell.
            let _ = Command::new("/bin/sh")
                .args(["-c", &format!("kill -{number} $$")])
                .exec();
            std::process::exit(128 + number)
        }
    }

    /// Columns and rows of the terminal on standard output.
    pub fn size() -> Option<(u16, u16)> {
        let size = rustix::termios::tcgetwinsize(io::stdout()).ok()?;
        Some((size.ws_col, size.ws_row))
    }

    /// The terminal processes escape sequences without a mode to enable.
    pub struct VirtualOutput;

    impl VirtualOutput {
        pub fn enter() -> io::Result<Self> {
            Ok(Self)
        }
    }

    /// Echo of the standard input turned off until the value is dropped.
    pub struct HiddenInput(Termios);

    impl HiddenInput {
        pub fn enter() -> io::Result<Self> {
            let stdin = io::stdin();
            let original = tcgetattr(&stdin)?;
            let mut hidden = original.clone();
            hidden.local_modes.remove(LocalModes::ECHO);
            tcsetattr(&stdin, OptionalActions::Now, &hidden)?;
            Ok(Self(original))
        }
    }

    impl Drop for HiddenInput {
        fn drop(&mut self) {
            let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
        }
    }

    impl RawMode {
        /// Raw input that leaves the processing of the output, so a line feed still returns.
        pub fn enter_input() -> io::Result<Self> {
            let raw = Self::enter()?;
            let stdin = io::stdin();
            let mut modes = tcgetattr(&stdin)?;
            modes
                .output_modes
                .insert(OutputModes::OPOST | OutputModes::ONLCR);
            tcsetattr(&stdin, OptionalActions::Now, &modes)?;
            Ok(raw)
        }

        /// Puts the standard input in raw mode until the value is dropped.
        pub fn enter() -> io::Result<Self> {
            let stdin = io::stdin();
            let original = tcgetattr(&stdin)?;
            let mut raw = original.clone();
            raw.make_raw();
            tcsetattr(&stdin, OptionalActions::Now, &raw)?;
            Ok(Self(original))
        }
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod system {
    use std::io;

    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
        ENABLE_PROCESSED_INPUT, ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetConsoleScreenBufferInfo,
        GetStdHandle, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    };

    pub struct RawMode(CONSOLE_MODE);

    fn set(stream: STD_HANDLE, mode: CONSOLE_MODE) -> io::Result<()> {
        // SAFETY: the handle is of this process and the call reads only its value arguments.
        let done = unsafe { SetConsoleMode(GetStdHandle(stream), mode) };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn get(stream: STD_HANDLE) -> io::Result<CONSOLE_MODE> {
        let mut mode = 0;
        // SAFETY: `mode` is a valid place for the value the call writes.
        let read = unsafe { GetConsoleMode(GetStdHandle(stream), &mut mode) };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(mode)
    }

    /// Columns and rows of the visible window of the console.
    pub fn size() -> Option<(u16, u16)> {
        // SAFETY: the structure holds integers only, valid as zeros.
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid place for the structure the call writes.
        let read =
            unsafe { GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) };
        let window = info.srWindow;
        (read != 0).then(|| {
            let span = |first: i16, last: i16| u16::try_from(last - first + 1).unwrap_or(0);
            (
                span(window.Left, window.Right),
                span(window.Top, window.Bottom),
            )
        })
    }

    /// Escape sequence processing of the console output, off by default in conhost.
    pub struct VirtualOutput(CONSOLE_MODE);

    impl VirtualOutput {
        pub fn enter() -> io::Result<Self> {
            let original = get(STD_OUTPUT_HANDLE)?;
            let wanted = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            set(STD_OUTPUT_HANDLE, original | wanted)?;
            Ok(Self(original))
        }
    }

    impl Drop for VirtualOutput {
        fn drop(&mut self) {
            let _ = set(STD_OUTPUT_HANDLE, self.0);
        }
    }

    /// Echo of the console input turned off until the value is dropped.
    pub struct HiddenInput(CONSOLE_MODE);

    impl HiddenInput {
        pub fn enter() -> io::Result<Self> {
            let original = get(STD_INPUT_HANDLE)?;
            set(STD_INPUT_HANDLE, original & !ENABLE_ECHO_INPUT)?;
            Ok(Self(original))
        }
    }

    impl Drop for HiddenInput {
        fn drop(&mut self) {
            let _ = set(STD_INPUT_HANDLE, self.0);
        }
    }

    impl RawMode {
        /// Raw input; the output keeps its own mode.
        pub fn enter_input() -> io::Result<Self> {
            Self::enter()
        }

        /// Puts the console input in raw mode until the value is dropped.
        pub fn enter() -> io::Result<Self> {
            let original = get(STD_INPUT_HANDLE)?;
            let cooked = ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT;
            set(
                STD_INPUT_HANDLE,
                original & !cooked | ENABLE_VIRTUAL_TERMINAL_INPUT,
            )?;
            Ok(Self(original))
        }
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = set(STD_INPUT_HANDLE, self.0);
        }
    }
}

#[cfg(unix)]
pub use system::Cooked;
pub use system::{HiddenInput, RawMode, VirtualOutput, size};
