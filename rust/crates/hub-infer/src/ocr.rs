//! The reader of the text of an image. Its process stays a while, because the pages of a document
//! and the frames of a video come one after the other.

use std::sync::Arc;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_memory::JobFailure;
use hub_memory::cancel::Cancel;
use tokio::time::timeout;

use crate::assets::Assets;
use crate::kept::Kept;
use crate::model::{Shared, unknown};
use crate::wire::{Ask, Layout, Reading, Role, Told};
use crate::worker::{Broken, Worker};

const ANSWER: Duration = Duration::from_secs(180);

pub struct Ocr {
    shared: Arc<Shared>,
    languages: Arc<Assets>,
    kept: Arc<Kept<Worker>>,
}

fn broken(broken: Broken) -> JobFailure {
    unknown(match broken {
        Broken::Refused(why) | Broken::Unstarted(why) => why,
        Broken::Left(_) => "El OCR se cerró antes de terminar".to_owned(),
    })
}

impl Ocr {
    pub fn new(shared: Arc<Shared>, languages: Arc<Assets>) -> Self {
        Self {
            kept: Kept::new(shared.idle),
            shared,
            languages,
        }
    }

    async fn worker(&self) -> Result<Worker, JobFailure> {
        if !self.languages.installed() {
            return Err(ContractError::new(409, "Falta descargar OCR local").into());
        }
        let folder = self.languages.folder();
        let started = Worker::start(&self.shared.program, Role::Ocr, folder);
        started.await.map_err(broken)
    }

    pub async fn read(
        &self,
        image: &[u8],
        layout: Layout,
        cancel: &Cancel,
    ) -> Result<Reading, JobFailure> {
        let mut place = self.kept.place();
        let work = async {
            let kept = place.as_mut().and_then(|place| place.take());
            let mut worker = match kept.and_then(Worker::alive) {
                Some(worker) => worker,
                None => self.worker().await?,
            };
            match worker.ask(&Ask::Read { layout }, &[image]).await {
                Ok((Told::Read(reading), _)) => Ok((Ok(reading), worker)),
                Ok(_) => Err(broken(Broken::Left(None))),
                // An image that cannot be read says nothing of the others.
                Err(refused @ Broken::Refused(_)) => Ok((Err(broken(refused)), worker)),
                Err(left) => Err(broken(left)),
            }
        };
        let done = cancel.or(timeout(ANSWER, work)).await;
        let done = done.ok_or_else(|| ContractError::new(499, "OCR cancelado"))?;
        let late = |_| ContractError::new(422, "OCR no respondió a tiempo");
        let (read, worker) = done.map_err(late)??;
        if let Some(worker) = self.kept.leave(place, worker) {
            worker.end().await;
        }
        read
    }

    pub async fn close(&self) {
        self.kept.close().await;
    }
}
