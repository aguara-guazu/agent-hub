//! `openSpeakerOCR` of 1.0.3, with the program of the models of this computer.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_infer::assets::{Assets, Kind};
use hub_infer::model::Shared;
use hub_infer::ocr::Ocr;
use hub_infer::wire::Layout;
use hub_js::JsValue;
use hub_memory::cancel::Cancel;
use tokio::sync::OnceCell;

use super::label::speaker_label;
use super::view::{MOST_BYTES, Sample};

/// The lines below this are not read.
const SURE: f64 = 75.0;
const LOOKS_EVERY: Duration = Duration::from_millis(200);

/// The picture could not be read. It tells nothing of what was in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unreadable;

impl From<ContractError> for Unreadable {
    fn from(_: ContractError) -> Self {
        Self
    }
}

pub struct Reader {
    ocr: Ocr,
    languages: Arc<Assets>,
    prepared: OnceCell<()>,
}

/// The picture as a file of an image.
pub fn png(sample: &Sample) -> Result<Vec<u8>, Unreadable> {
    let side = |side: usize| u32::try_from(side).map_err(|_| Unreadable);
    let picture = &sample.picture;
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, side(picture.width)?, side(picture.height)?);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let written = encoder.write_header().and_then(|mut writer| {
        writer.write_image_data(&picture.points)?;
        writer.finish()
    });
    written.map_err(|_| Unreadable)?;
    Ok(file)
}

impl Reader {
    /// `memory` is the folder of the memory, whose languages of the OCR are shared.
    #[must_use]
    pub fn new(memory: &Path, shared: Arc<Shared>) -> Self {
        let languages = Assets::new(Kind::Ocr, memory, shared.clone());
        Self {
            ocr: Ocr::new(shared, languages.clone()),
            languages,
            prepared: OnceCell::new(),
        }
    }

    /// Brings the languages when they are missing and checks them, once.
    async fn prepare(&self) -> Result<(), Unreadable> {
        if !self.languages.installed() {
            self.languages.install()?;
            let downloading = JsValue::String("downloading".into());
            while self.languages.status().get("state") == Some(&downloading) {
                tokio::time::sleep(LOOKS_EVERY).await;
            }
        }
        for file in self.languages.files() {
            self.languages.verified(file.name).await?;
        }
        Ok(())
    }

    /// The name that the picture shows, when it shows only one.
    pub async fn read(
        &self,
        picture: &[u8],
        tile: bool,
        cancel: &Cancel,
    ) -> Result<Option<String>, Unreadable> {
        if picture.len() > MOST_BYTES {
            return Ok(None);
        }
        let prepared = self.prepared.get_or_try_init(|| self.prepare());
        cancel.or(prepared).await.ok_or(Unreadable)??;
        let layout = match tile {
            true => Layout::Line,
            false => Layout::Sparse,
        };
        let reading = self.ocr.read(picture, layout, cancel).await;
        let reading = reading.map_err(|_| Unreadable)?;
        let lines = reading.parts.iter().filter(|part| part.confidence >= SURE);
        let lines: Vec<&str> = lines.map(|part| part.text.as_str()).collect();
        Ok(speaker_label(&lines.join("\n"), tile))
    }

    /// Stops the download in course and the process of the OCR.
    pub async fn close(&self) {
        self.languages.cancel().await;
        self.ocr.close().await;
    }
}
