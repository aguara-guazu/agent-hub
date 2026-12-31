//! The reader of PDF. Its process keeps the last document, because its pages are asked one by one.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_memory::JobFailure;
use hub_memory::cancel::Cancel;
use hub_memory::transcriptions::runtime::{PageUse, PdfText};
use tokio::time::timeout;

use crate::kept::Kept;
use crate::model::Shared;
use crate::wire::{Ask, Role, Told};
use crate::worker::{Broken, Worker};

const ANSWER: Duration = Duration::from_secs(180);

struct Open {
    worker: Worker,
    document: Vec<u8>,
    pages: u32,
}

pub struct Reader {
    shared: Arc<Shared>,
    kept: Arc<Kept<Open>>,
}

fn unread(message: impl Into<String>) -> ContractError {
    ContractError::new(422, message.into())
}

fn broken(broken: Broken) -> ContractError {
    match broken {
        Broken::Refused(why) => unread(why),
        Broken::Left(_) => unread("El lector PDF se cerró antes de terminar"),
        Broken::Unstarted(_) => unread("El lector PDF no pudo procesar este archivo"),
    }
}

impl Open {
    async fn new(shared: &Shared, document: &[u8]) -> Result<Self, ContractError> {
        let started = Worker::start(&shared.program, Role::Pdf, Path::new(""));
        let mut worker = started.await.map_err(broken)?;
        let told = worker.ask(&Ask::Document, &[document]).await;
        let pages = match told.map_err(broken)?.0 {
            Told::Document { pages } => pages,
            _ => return Err(broken(Broken::Left(None))),
        };
        Ok(Self {
            worker,
            document: document.to_owned(),
            pages,
        })
    }

    fn of(self, document: &[u8]) -> Option<Self> {
        let worker = self.worker.alive().filter(|_| self.document == document)?;
        Some(Self { worker, ..self })
    }

    async fn page(&mut self, page: u32, wanted: PageUse) -> Result<PdfText, Broken> {
        let index = page.checked_sub(1).filter(|index| *index < self.pages);
        let missing = || Broken::Refused("La página no existe en este PDF".to_owned());
        let index = index.ok_or_else(missing)?;
        let ask = Ask::Page {
            index,
            vision: wanted.vision,
            ocr: wanted.ocr,
        };
        let (told, mut images) = self.worker.ask(&ask, &[]).await?;
        let Told::Page { text, needs_ocr } = told else {
            return Err(Broken::Left(None));
        };
        Ok(PdfText {
            pages: self.pages,
            text,
            needs_ocr,
            image: images.pop(),
        })
    }
}

impl Reader {
    pub fn new(shared: Arc<Shared>) -> Self {
        Self {
            kept: Kept::new(shared.idle),
            shared,
        }
    }

    pub async fn page(
        &self,
        document: &[u8],
        page: u32,
        wanted: PageUse,
        cancel: &Cancel,
    ) -> Result<PdfText, JobFailure> {
        let mut place = self.kept.place();
        let work = async {
            let kept = place.as_mut().and_then(|place| place.take());
            let mut open = match kept.and_then(|open| open.of(document)) {
                Some(open) => open,
                None => Open::new(&self.shared, document).await?,
            };
            match open.page(page, wanted).await {
                Ok(read) => Ok((Ok(read), open)),
                // A page that cannot be read says nothing of the others.
                Err(Broken::Refused(why)) => Ok((Err(unread(why)), open)),
                Err(left) => Err(broken(left)),
            }
        };
        let late = || unread("El lector PDF no respondió a tiempo");
        let done = cancel.or(timeout(ANSWER, work)).await;
        let cancelled = || ContractError::new(499, "Procesamiento PDF cancelado");
        let (read, open) = done.ok_or_else(cancelled)?.map_err(|_| late())??;
        if let Some(open) = self.kept.leave(place, open) {
            open.worker.end().await;
        }
        Ok(read?)
    }

    pub async fn close(&self) {
        self.kept.close().await;
    }
}
