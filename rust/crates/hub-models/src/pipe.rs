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
fn output() -> io::Result<File> {
    use std::os::windows::io::AsHandle as _;

    Ok(io::stdout().as_handle().try_clone_to_owned()?.into())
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
