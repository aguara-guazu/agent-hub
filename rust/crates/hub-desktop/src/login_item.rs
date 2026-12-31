//! The login item of the system, as Electron 44 registers it for 1.0.x, so that whoever comes from
//! it keeps one entry: on macOS the main app service of `SMAppService`, on Windows the value of the
//! `Run` key named as the application, with `--hidden`.

#[cfg(target_os = "macos")]
pub use macos::MainApp;
#[cfg(windows)]
pub use windows::RunKey;

/// `APP_BUNDLE_ID`: the name of the value in the `Run` key.
pub const RUN_VALUE: &str = "io.craftech.agenthub";
const HIDDEN: &str = "--hidden";

/// `AddQuoteForArg` of Electron: the rules of `CommandLineToArgvW`.
pub fn quoted(argument: &str) -> String {
    if !argument.contains([' ', '\\', '"']) {
        return argument.to_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for character in argument.chars() {
        if character == '\\' {
            backslashes += 1;
            continue;
        }
        // Backslashes are escapes only before a quote.
        let times = if character == '"' { 2 } else { 1 };
        out.extend(std::iter::repeat_n('\\', backslashes * times));
        backslashes = 0;
        if character == '"' {
            out.push('\\');
        }
        out.push(character);
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// The value written for the app.
pub fn run_command(executable: &str) -> String {
    let executable = executable
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(executable);
    format!("{} {HIDDEN}", quoted(executable))
}

/// Whether the command line of an entry starts this executable, whatever its arguments. It is what
/// `migrateWindowsLoginItem` selects: Electron reports `--hidden` as a switch, never among the
/// arguments that `main.ts` looks at.
pub fn starts(command: &str, executable: &str) -> bool {
    let command = command.trim_start();
    let program = match command.strip_prefix('"') {
        Some(inner) => inner.split('"').next(),
        None => command.split([' ', '\t']).next(),
    };
    program.is_some_and(|program| program.to_lowercase() == executable.to_lowercase())
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos {
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    use crate::Error;
    use crate::autostart::LoginItem;

    /// The app that runs, registered by its bundle identifier. macOS 13 or later.
    pub struct MainApp;

    impl LoginItem for MainApp {
        fn open_at_login(&self) -> Result<bool, Error> {
            // SAFETY: a class method and a property without arguments; the deployment target of the
            // app has `SMAppService`, and the service is retained while it is read.
            let status = unsafe { SMAppService::mainAppService().status() };
            Ok(status == SMAppServiceStatus::Enabled)
        }

        fn set_open_at_login(&self, enabled: bool) -> Result<(), Error> {
            // SAFETY: as above; the error comes back retained.
            let done = unsafe {
                let service = SMAppService::mainAppService();
                if enabled {
                    service.registerAndReturnError()
                } else {
                    service.unregisterAndReturnError()
                }
            };
            done.map_err(|error| {
                Error::Command(format!(
                    "Unable to set login item: {}",
                    error.localizedDescription()
                ))
            })
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::io;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
        RegCloseKey, RegDeleteValueW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW,
    };

    use super::{RUN_VALUE, run_command, starts};
    use crate::Error;
    use crate::autostart::LoginItem;

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const APPROVED: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    /// Longest name of a value, and room for a command line.
    const NAME_UNITS: usize = 16_384;
    const DATA_BYTES: usize = 65_536;

    /// The `Run` key of the person.
    pub struct RunKey {
        pub executable: String,
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn checked(code: u32) -> Result<(), Error> {
        if code == ERROR_SUCCESS {
            Ok(())
        } else {
            #[allow(clippy::cast_possible_wrap)]
            Err(Error::Io(io::Error::from_raw_os_error(code as i32)))
        }
    }

    fn text(bytes: &[u8]) -> String {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16_lossy(&units)
    }

    struct Key(HKEY);

    impl Key {
        fn open(root: HKEY, path: &str, access: u32) -> Result<Self, Error> {
            let mut key: HKEY = ptr::null_mut();
            // SAFETY: `path` ends in a null and outlives the call; `key` receives the handle.
            let code = unsafe { RegOpenKeyExW(root, wide(path).as_ptr(), 0, access, &raw mut key) };
            checked(code).map(|()| Self(key))
        }

        fn read(&self, name: &str) -> Option<String> {
            let mut data = vec![0; DATA_BYTES];
            let mut size = u32::try_from(data.len()).ok()?;
            // SAFETY: `data` has `size` bytes and both outlive the call.
            let code = unsafe {
                RegQueryValueExW(
                    self.0,
                    wide(name).as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    data.as_mut_ptr(),
                    &raw mut size,
                )
            };
            (code == ERROR_SUCCESS).then(|| text(&data[..size as usize]))
        }

        fn write(&self, name: &str, value: &str) -> Result<(), Error> {
            let data = wide(value);
            let size = u32::try_from(data.len() * 2)
                .map_err(|_| Error::Command("el valor es demasiado largo".to_owned()))?;
            // SAFETY: `data` has `size` bytes, ending in a null.
            let code = unsafe {
                RegSetValueExW(
                    self.0,
                    wide(name).as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr().cast(),
                    size,
                )
            };
            checked(code)
        }

        fn delete(&self, name: &str) -> Result<(), Error> {
            // SAFETY: `name` ends in a null and outlives the call.
            match unsafe { RegDeleteValueW(self.0, wide(name).as_ptr()) } {
                ERROR_FILE_NOT_FOUND => Ok(()),
                code => checked(code),
            }
        }

        /// Names and texts of every value.
        fn values(&self) -> Result<Vec<(String, String)>, Error> {
            let mut found = Vec::new();
            let mut name = vec![0; NAME_UNITS];
            let mut data = vec![0; DATA_BYTES];
            for index in 0.. {
                let mut units = u32::try_from(name.len()).unwrap_or(u32::MAX);
                let mut bytes = u32::try_from(data.len()).unwrap_or(u32::MAX);
                // SAFETY: each buffer has the length that goes with it.
                let code = unsafe {
                    RegEnumValueW(
                        self.0,
                        index,
                        name.as_mut_ptr(),
                        &raw mut units,
                        ptr::null(),
                        ptr::null_mut(),
                        data.as_mut_ptr(),
                        &raw mut bytes,
                    )
                };
                if code == ERROR_NO_MORE_ITEMS {
                    break;
                }
                checked(code)?;
                let name = String::from_utf16_lossy(&name[..units as usize]);
                found.push((name, text(&data[..bytes as usize])));
            }
            Ok(found)
        }
    }

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by `open` and is closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    /// Removes the value and what the task manager remembers of it.
    fn forget(name: &str) -> Result<(), Error> {
        if let Ok(approved) = Key::open(HKEY_CURRENT_USER, APPROVED, KEY_SET_VALUE) {
            approved.delete(name)?;
        }
        Key::open(HKEY_CURRENT_USER, RUN, KEY_SET_VALUE)?.delete(name)
    }

    impl RunKey {
        /// Every entry that starts this executable, under any name, leaves the one of the app.
        /// Not for an isolated instance.
        pub fn migrate(&self) -> Result<(), Error> {
            let mut values = Key::open(HKEY_CURRENT_USER, RUN, KEY_QUERY_VALUE)?.values()?;
            if let Ok(machine) = Key::open(HKEY_LOCAL_MACHINE, RUN, KEY_QUERY_VALUE) {
                values.extend(machine.values()?);
            }
            let mut found = false;
            for (name, command) in values {
                if starts(&command, &self.executable) {
                    forget(&name)?;
                    found = true;
                }
            }
            if found {
                self.set_open_at_login(true)?;
            }
            Ok(())
        }
    }

    impl LoginItem for RunKey {
        fn open_at_login(&self) -> Result<bool, Error> {
            let value = Key::open(HKEY_CURRENT_USER, RUN, KEY_QUERY_VALUE)?.read(RUN_VALUE);
            Ok(value == Some(run_command(&self.executable)))
        }

        fn set_open_at_login(&self, enabled: bool) -> Result<(), Error> {
            if !enabled {
                return forget(RUN_VALUE);
            }
            Key::open(HKEY_CURRENT_USER, RUN, KEY_SET_VALUE)?
                .write(RUN_VALUE, &run_command(&self.executable))?;
            if let Ok(approved) = Key::open(HKEY_CURRENT_USER, APPROVED, KEY_SET_VALUE) {
                approved.delete(RUN_VALUE)?;
            }
            Ok(())
        }
    }
}
