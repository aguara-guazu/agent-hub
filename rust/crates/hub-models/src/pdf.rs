//! The text and the image of the pages of a document.

use std::path::Path;

use hub_infer::wire::{Ask, Told};
use pdfium_render::prelude::{
    PdfColor, PdfDocument, PdfPageText, PdfPageTextChar, PdfRenderConfig, Pdfium, PdfiumError,
};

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

/// The part of its size that is between two words, at least, on top of what is between the
/// letters around them.
const APART: f32 = 0.19;
/// With this one there are two words, also where all the letters are far from each other: it is
/// less than a space of a font of fixed width and more than what a title leaves.
const FAR: f32 = 0.55;
/// The letters on each side that tell what is usual.
const AROUND: usize = 12;

/// Everything that the page says, in its order. This version of the library loses the spaces of
/// the texts that place each word by itself; those come back.
fn said(text: &PdfPageText) -> String {
    let characters = text.chars();
    let mut letters = Vec::new();
    // What is between two letters that follow each other, and where the second one is.
    let mut gaps: Vec<(usize, f32)> = Vec::new();
    let mut before = None;
    for character in characters.iter() {
        let letter = match character.is_hyphen() {
            Ok(true) => Some('\u{fffe}'),
            _ => character.unicode_char().filter(|letter| *letter != '\0'),
        };
        let Some(letter) = letter else {
            continue;
        };
        let word = !letter.is_whitespace();
        if let Some(before) = before.filter(|_| word)
            && let Ok(Some(gap)) = between(&before, &character)
        {
            gaps.push((letters.len(), gap));
        }
        letters.push(letter);
        before = word.then_some(character);
    }
    let mut said = String::with_capacity(letters.len());
    let mut gap = 0;
    for (index, letter) in letters.into_iter().enumerate() {
        if gaps.get(gap).is_some_and(|(at, _)| *at == index) {
            if are_apart(&gaps, gap) {
                said.push(' ');
            }
            gap += 1;
        }
        said.push(letter);
    }
    said
}

/// What two letters of one text leave between them, as a part of their size.
fn between(one: &PdfPageTextChar, other: &PdfPageTextChar) -> Result<Option<f32>, PdfiumError> {
    let ((_, line), (start, other_line)) = (one.origin()?, other.origin()?);
    let size = one.scaled_font_size().max(other.scaled_font_size()).value;
    let together = (line.value - other_line.value).abs() < size * 0.3;
    // Each text has its own place, and what is between two of them is known to the library.
    if !together || one.text_object()?.matrix()? != other.text_object()?.matrix()? {
        return Ok(None);
    }
    Ok(Some(
        (start.value - one.loose_bounds()?.right().value) / size,
    ))
}

/// Whether the gap number `index` is the one of two words.
fn are_apart(gaps: &[(usize, f32)], index: usize) -> bool {
    let Some((_, gap)) = gaps.get(index).filter(|(_, gap)| *gap >= APART) else {
        return false;
    };
    let last = gaps.len().min(index + AROUND + 1);
    let around = gaps.get(index.saturating_sub(AROUND)..last);
    let mut around: Vec<f32> = around.into_iter().flatten().map(|(_, gap)| *gap).collect();
    around.sort_by(f32::total_cmp);
    let usual = around.get(around.len() / 2).copied().unwrap_or_default();
    *gap >= FAR || gap - usual.max(0.0) >= APART
}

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

pub fn png(pixels: &[u8], width: u32, height: u32) -> Result<Vec<u8>, png::EncodingError> {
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
        let text = said(&page.text().map_err(failed)?);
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
            _ => refused("El lector PDF no pudo procesar este archivo"),
        }
    }
}
