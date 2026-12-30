//! Raw mode of the terminal of the person, restored on every way out.

#[cfg(unix)]
mod system {
    use std::io;

    use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};

    pub struct RawMode(Termios);

    impl RawMode {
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
        CONSOLE_MODE, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
        SetConsoleMode,
    };

    pub struct RawMode(CONSOLE_MODE);

    fn set(mode: CONSOLE_MODE) -> io::Result<()> {
        // SAFETY: the handle is of this process and the call reads only its value arguments.
        let done = unsafe { SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), mode) };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    impl RawMode {
        /// Puts the console input in raw mode until the value is dropped.
        pub fn enter() -> io::Result<Self> {
            let mut original = 0;
            // SAFETY: `original` is a valid place for the mode the call writes.
            let read = unsafe { GetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), &mut original) };
            if read == 0 {
                return Err(io::Error::last_os_error());
            }
            let cooked = ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT;
            set(original & !cooked | ENABLE_VIRTUAL_TERMINAL_INPUT)?;
            Ok(Self(original))
        }
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = set(self.0);
        }
    }
}

pub use system::RawMode;
