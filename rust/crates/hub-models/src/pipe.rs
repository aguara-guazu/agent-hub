//! The pipes with the hub.

use std::fs::File;
use std::io::{self, BufReader};
use std::sync::mpsc;

use hub_infer::wire::{Ask, Told, read, write};

use crate::{Failure, Model};

/// The output, away from the libraries that write in the one of the process.
#[cfg(unix)]
fn output() -> io::Result<File> {
    use std::os::fd::AsFd as _;

    let own = io::stdout().as_fd().try_clone_to_owned()?;
    let nowhere = File::options().write(true).open("/dev/null")?;
    rustix::stdio::dup2_stdout(nowhere)?;
    Ok(own.into())
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn output() -> io::Result<File> {
    use std::os::windows::io::{AsHandle as _, AsRawHandle as _, IntoRawHandle as _};
    use windows_sys::Win32::System::Console::{STD_OUTPUT_HANDLE, SetStdHandle};

    let own = io::stdout().as_handle().try_clone_to_owned()?;
    let nowhere = File::options().write(true).open("NUL")?;
    // A library with a C runtime of its own takes the handle of the process when it loads.
    // SAFETY: the handle is open, and no one closes it until the process ends.
    if unsafe { SetStdHandle(STD_OUTPUT_HANDLE, nowhere.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // The shared C runtime keeps a descriptor.
    // SAFETY: the descriptor owns a handle that is only its own; 1 is the one of the output.
    let is_apart = unsafe {
        let handle = nowhere.try_clone()?.into_raw_handle();
        let nowhere = libc::open_osfhandle(handle as libc::intptr_t, libc::O_WRONLY);
        nowhere >= 0 && libc::dup2(nowhere, 1) == 0
    };
    std::mem::forget(nowhere);
    match is_apart {
        true => Ok(own.into()),
        false => Err(io::Error::last_os_error()),
    }
}

/// Reads apart from the work, to know at any moment that the hub left.
fn asked() -> io::Result<mpsc::Receiver<(Ask, Vec<Vec<u8>>)>> {
    let (sender, receiver) = mpsc::channel();
    let listen = move || {
        let mut input = BufReader::new(io::stdin());
        while let Ok(Some(asked)) = read(&mut input) {
            if sender.send(asked).is_err() {
                break;
            }
        }
        std::process::exit(0);
    };
    std::thread::Builder::new().spawn(listen)?;
    Ok(receiver)
}

pub fn serve(load: impl FnOnce() -> Result<Box<dyn Model>, Failure>) -> io::Result<()> {
    let mut output = output()?;
    let asked = asked()?;
    let mut model = match load() {
        Ok(model) => model,
        Err(why) => return write(&mut output, &Told::Refused(why), &[]),
    };
    write(&mut output, &Told::Ready, &[])?;
    for (ask, blobs) in asked {
        let (told, blobs) = match model.answer(ask, blobs) {
            Ok(answer) => answer,
            Err(why) => (Told::Refused(why), Vec::new()),
        };
        let blobs: Vec<&[u8]> = blobs.iter().map(Vec::as_slice).collect();
        write(&mut output, &told, &blobs)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::io::Write as _;
    use std::process::Command;

    const INSIDE: &str = "HUB_MODELS_OUTPUT";

    /// Runs again as the program whose output it reads.
    #[test]
    #[allow(unsafe_code)]
    fn a_library_does_not_write_in_the_output_of_the_program() {
        if std::env::var_os(INSIDE).is_some() {
            let mut output = super::output().unwrap();
            output.write_all(b"<before>").unwrap();
            // SAFETY: the text ends in zero; a null stream flushes them all.
            unsafe {
                libc::puts(c"from C".as_ptr());
                libc::fflush(std::ptr::null_mut());
            }
            std::io::stdout().write_all(b"from Rust\n").unwrap();
            output.write_all(b"<after>").unwrap();
            return;
        }
        let name = "pipe::tests::a_library_does_not_write_in_the_output_of_the_program";
        let told = Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture"])
            .env(INSIDE, "1")
            .output()
            .unwrap();
        let told = String::from_utf8(told.stdout).unwrap();
        assert!(told.ends_with("<before><after>"), "{told}");
    }
}
