//! `agenthub-infer <role> <libraries> <model>`: runs one model and answers what the hub asks
//! through its pipes. It ends when the hub closes its input, whatever it is doing.
//! `agenthub-infer libraries <libraries>` only says whether they open.

mod audio;
mod ceiling;
mod library;
mod ocr;
mod pdf;
mod picture;
mod pipe;
mod sound;
mod speech;
mod text;
mod vision;
mod voices;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use hub_infer::wire::{Ask, Role, Told};

/// What went wrong, for the person.
type Failure = String;
type Answer = Result<(Told, Vec<Vec<u8>>), Failure>;

/// A model in memory.
trait Model {
    fn answer(&mut self, ask: Ask, blobs: Vec<Vec<u8>>) -> Answer;
}

fn load(role: Role, libraries: PathBuf, model: PathBuf) -> Result<Box<dyn Model>, Failure> {
    match role {
        Role::Text => {
            let environment = library::onnx(&libraries)?;
            Ok(Box::new(text::Gemma::load(&environment, &model)?))
        }
        Role::Vision => Ok(Box::new(vision::Vision::load(&libraries, &model)?)),
        Role::Audio => Ok(Box::new(audio::Audio::load(&libraries, &model)?)),
        Role::Pdf => {
            ceiling::watch(ceiling::MOST).map_err(library::told)?;
            Ok(Box::new(pdf::Reader::load(&libraries)?))
        }
        Role::Voices => Ok(Box::new(voices::Voices::load(&libraries, &model)?)),
        Role::Ocr => {
            ceiling::watch(ceiling::MOST).map_err(library::told)?;
            Ok(Box::new(ocr::Ocr::load(&libraries, &model)?))
        }
        Role::Speech => Ok(Box::new(speech::Speech::load(&libraries, &model)?)),
    }
}

/// Whether the system opens every library, without any model.
fn libraries(folder: &Path) -> Result<(), Failure> {
    library::onnx(folder)?;
    picture::Pictures::load(folder)?;
    pdf::Reader::load(folder)?;
    voices::Voices::load(folder, Path::new(""))?;
    Ok(())
}

/// The library of the models tells its maker how it is used, unless this is here before it begins.
#[allow(unsafe_code)]
fn keep_to_itself() {
    // SAFETY: the process has a single thread yet.
    unsafe { std::env::set_var("ORT_DISABLE_TELEMETRY", "1") };
}

fn main() -> ExitCode {
    keep_to_itself();
    let mut arguments = std::env::args_os().skip(1);
    let role = arguments.next();
    if role.as_deref() == Some("libraries".as_ref()) {
        return match libraries(Path::new(&arguments.next().unwrap_or_default())) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    let role = role.and_then(|role| Role::named(role.to_str()?));
    let (Some(role), Some(libraries), Some(model)) = (role, arguments.next(), arguments.next())
    else {
        eprintln!("agenthub-infer <role> <libraries> <model>");
        return ExitCode::from(2);
    };
    match pipe::serve(|| load(role, libraries.into(), model.into())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
