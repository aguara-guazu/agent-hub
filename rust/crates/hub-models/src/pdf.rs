//! The text and the image of the pages of a document.

use std::path::Path;

use hub_infer::wire::{Ask, Told};
use pdfium_render::prelude::{PdfColor, PdfDocument, PdfRenderConfig, Pdfium};

use crate::{Answer, Failure, Model};

const MOST_PAGES: u32 = 200;
const MOST_UNITS: usize = 500_000;
/// A page with less text than this is taken for an image of one.
const LITTLE: usize = 40;
/// The longest side of an image, in pixels, and how much a small page grows.
const SIDE: f64 = 1600.0;
const MOST_SCALE: f64 = 2.0;
const MOST_POINTS: f64 = 1_000_000.0;

const UNREAD: &str = "No se pudo abrir el PDF. Verificá que sea válido y no requiera contraseña.";

pub struct Reader {
    library: &'static Pdfium,
    document: Option<PdfDocument<'static>>,
}

/// As `trim` of the text in JavaScript.
fn is_blank(character: char) -> bool {
    character == '\u{feff}' || character.is_whitespace() && character != '\u{85}'
}

fn refused<T>(why: &str) -> Result<T, Failure> {
    Err(why.to_owned())
}

fn png(pixels: &[u8], width: u32, height: u32) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(pixels)?;
    Ok(out)
}

impl Reader {
    pub fn load(libraries: &Path) -> Result<Self, Failure> {
        let path = Pdfium::pdfium_platform_library_name_at_path(libraries);
        let library = Pdfium::bind_to_library(path);
        let library = library.map_err(|_| "El lector PDF no pudo procesar este archivo")?;
        Ok(Self {
            // For as long as the process, like the documents it opens.
            library: Box::leak(Box::new(Pdfium::new(library))),
            document: None,
        })
    }

    fn open(&mut self, document: Vec<u8>) -> Answer {
        self.document = None;
        let document = self.library.load_pdf_from_byte_vec(document, None);
        let document = document.map_err(|_| UNREAD)?;
        let pages = u32::try_from(document.pages().len()).unwrap_or_default();
        if !(1..=MOST_PAGES).contains(&pages) {
            return refused("El procesamiento PDF admite entre 1 y 200 páginas");
        }
        self.document = Some(document);
        Ok((Told::Document { pages }, Vec::new()))
    }

    fn page(&self, index: u32, vision: bool, ocr: bool) -> Answer {
        const NOT_HERE: &str = "La página no existe en este PDF";
        let failed = |_| "No se pudo leer la página PDF";
        let document = self.document.as_ref().ok_or(NOT_HERE)?;
        let index = index.try_into().map_err(|_| NOT_HERE)?;
        let page = document.pages().get(index).map_err(|_| NOT_HERE)?;
        let text = page.text().map_err(failed)?.all();
        let text = text.trim_matches(is_blank).to_owned();
        let units = hub_js::utf16_len(&text);
        if units > MOST_UNITS {
            return refused("Una página supera el límite local de texto");
        }
        let needs_ocr = ocr && units < LITTLE;
        let mut image = Vec::new();
        if vision || needs_ocr {
            let (width, height) = (page.width().value, page.height().value);
            let (width, height) = (f64::from(width), f64::from(height));
            let longest = width.max(height);
            if !longest.is_finite() || longest <= 0.0 || longest > MOST_POINTS {
                return refused("El PDF contiene una página con dimensiones inválidas");
            }
            let scale = (SIDE / longest).min(MOST_SCALE);
            let scaled = |side: f64| ((side.floor() * scale).floor()) as i32;
            let config = PdfRenderConfig::new()
                .set_target_size(scaled(width), scaled(height))
                .render_annotations(true)
                .use_lcd_text_rendering(true)
                .render_form_data(false)
                .set_clear_color(PdfColor::WHITE);
            let drawn = page.render_with_config(&config).map_err(failed)?;
            let pixels = drawn.as_rgba_bytes();
            let (each, _) = pixels.as_chunks::<4>();
            let colors: Vec<u8> = each.iter().flat_map(|[r, g, b, _]| [*r, *g, *b]).collect();
            let side = |side: i32| u32::try_from(side).unwrap_or_default();
            let drawn = png(&colors, side(drawn.width()), side(drawn.height()));
            image.push(drawn.map_err(|_| "No se pudo leer la página PDF")?);
        }
        Ok((Told::Page { text, needs_ocr }, image))
    }
}

impl Model for Reader {
    fn answer(&mut self, ask: Ask, mut blobs: Vec<Vec<u8>>) -> Answer {
        match ask {
            Ask::Document => self.open(blobs.pop().unwrap_or_default()),
            Ask::Page { index, vision, ocr } => self.page(index, vision, ocr),
            Ask::Texts { .. } => refused("El lector PDF no pudo procesar este archivo"),
        }
    }
}
