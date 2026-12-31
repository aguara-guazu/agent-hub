//! What the hub and the process of a model say to each other through its pipes.
//!
//! A frame is a mark, the length of its head as `u32`, how many blobs it has as `u32`, the length
//! of each one as `u64`, the head in JSON and the blobs. Numbers are little-endian.

use std::io::{self, Read, Write};
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

const MARK: [u8; 4] = *b"AHM1";
/// Of a whole frame. The frames of a video hold up to 512 MiB.
const MOST: u64 = 1 << 30;
const MOST_BLOBS: usize = 1024;

/// The work of one process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Text,
    Vision,
    Audio,
    Speech,
    Pdf,
    Voices,
    Ocr,
}

impl Role {
    pub const ALL: [Self; 7] = [
        Self::Text,
        Self::Vision,
        Self::Audio,
        Self::Speech,
        Self::Pdf,
        Self::Voices,
        Self::Ocr,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Vision => "vision",
            Self::Audio => "audio",
            Self::Speech => "speech",
            Self::Pdf => "pdf",
            Self::Voices => "voices",
            Self::Ocr => "ocr",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.name() == name)
    }
}

/// How the text of an image is laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Layout {
    Document,
    Line,
    /// Here and there.
    Sparse,
}

/// What the hub asks, one thing at a time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Ask {
    /// The vector of each text.
    Texts { texts: Vec<String>, query: bool },
    /// The vector of the image in the blob, as it came in its file.
    Image,
    /// The one of the video whose frames are the blobs.
    Video,
    /// The one of the samples in the blob, mono at 16 kHz.
    Audio,
    /// What is said in the samples of the blob, that are at most 30 seconds.
    Speech { language: String },
    /// Where somebody speaks in a file of samples, mono at 16 kHz.
    Speaking { pcm: PathBuf },
    /// Who speaks in it. The blob, when there is one, holds the only seconds that count, as pairs
    /// of `f64`.
    Voices { pcm: PathBuf },
    /// How the only voice of the seconds of the blob is.
    Voice { pcm: PathBuf },
    /// The text of the image in the blob, as it came in its file.
    Read { layout: Layout },
    /// The blob is the document that the next pages belong to.
    Document,
    /// `index` counts from zero.
    Page { index: u32, vision: bool, ocr: bool },
}

/// What the process answers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Told {
    /// Once, before anything is asked: the model is loaded and it works.
    Ready,
    /// The blob holds the vectors, one after the other, as `f32`.
    Vectors,
    Speech(Vec<Phrase>),
    /// The blob holds the start and the end of each one, as `f64`.
    Spans,
    /// The first blob holds the start, the end and the voice of each turn, and the second one the
    /// seconds and the vector of each of the `count` voices, all as `f64`.
    Voices {
        count: usize,
    },
    Read(Reading),
    Document {
        pages: u32,
    },
    /// Its image, when there is one, is the blob.
    Page {
        text: String,
        needs_ocr: bool,
    },
    /// The text is for the person. Before [`Told::Ready`] it is the last thing that is told.
    Refused(String),
}

/// The text of an image. The sides and the areas are the ones of the image as it was prepared.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub width: usize,
    pub height: usize,
    pub text: String,
    /// From 0 to 100, as the one of each part.
    pub confidence: f64,
    /// The paragraphs of a document, and the lines of the rest.
    pub parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub text: String,
    pub confidence: f64,
    /// Its left, top, right and bottom.
    pub area: [i32; 4],
}

/// In seconds from the start of what was heard.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Phrase {
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub text: String,
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn opening<T: Serialize>(head: &T, blobs: &[&[u8]]) -> io::Result<Vec<u8>> {
    let head = serde_json::to_vec(head)?;
    let length = u32::try_from(head.len()).map_err(|_| invalid("head"))?;
    let count = u32::try_from(blobs.len()).map_err(|_| invalid("blobs"))?;
    let mut out = Vec::with_capacity(12 + 8 * blobs.len() + head.len());
    out.extend(MARK);
    out.extend(length.to_le_bytes());
    out.extend(count.to_le_bytes());
    for blob in blobs {
        out.extend((blob.len() as u64).to_le_bytes());
    }
    out.extend(head);
    Ok(out)
}

struct Shape {
    head: usize,
    blobs: usize,
}

impl Shape {
    fn read(start: &[u8; 12]) -> io::Result<Self> {
        let [mark @ .., a, b, c, d, e, f, g, h] = *start;
        let head = u32::from_le_bytes([a, b, c, d]) as usize;
        let blobs = u32::from_le_bytes([e, f, g, h]) as usize;
        let sound = mark == MARK && head as u64 <= MOST && blobs <= MOST_BLOBS;
        sound
            .then_some(Self { head, blobs })
            .ok_or_else(|| invalid("frame"))
    }

    fn lengths(&self, bytes: &[u8]) -> io::Result<Vec<usize>> {
        let (each, _) = bytes.as_chunks::<8>();
        let lengths: Vec<u64> = each.iter().map(|one| u64::from_le_bytes(*one)).collect();
        let whole = lengths
            .iter()
            .try_fold(self.head as u64, |sum, one| sum.checked_add(*one));
        if whole.is_none_or(|whole| whole > MOST) {
            return Err(invalid("frame"));
        }
        let lengths = lengths.into_iter().map(usize::try_from);
        lengths
            .collect::<Result<_, _>>()
            .map_err(|_| invalid("frame"))
    }
}

/// A frame, as the process of a model writes it.
pub fn write<T: Serialize>(to: &mut impl Write, head: &T, blobs: &[&[u8]]) -> io::Result<()> {
    to.write_all(&opening(head, blobs)?)?;
    for blob in blobs {
        to.write_all(blob)?;
    }
    to.flush()
}

/// A frame, as the process of a model reads it. `None` when there are no more.
pub fn read<T: DeserializeOwned>(from: &mut impl Read) -> io::Result<Option<(T, Vec<Vec<u8>>)>> {
    let mut start = [0; 12];
    match from.read_exact(&mut start) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        read => read?,
    }
    let shape = Shape::read(&start)?;
    let mut bytes = vec![0; 8 * shape.blobs];
    from.read_exact(&mut bytes)?;
    let lengths = shape.lengths(&bytes)?;
    let mut take = |length: usize| {
        let mut bytes = vec![0; length];
        from.read_exact(&mut bytes).map(|()| bytes)
    };
    let head = serde_json::from_slice(&take(shape.head)?)?;
    let blobs = lengths.into_iter().map(take).collect::<io::Result<_>>()?;
    Ok(Some((head, blobs)))
}

/// [`write`] of the hub.
pub async fn send<T: Serialize>(
    to: &mut (impl AsyncWrite + Unpin),
    head: &T,
    blobs: &[&[u8]],
) -> io::Result<()> {
    to.write_all(&opening(head, blobs)?).await?;
    for blob in blobs {
        to.write_all(blob).await?;
    }
    to.flush().await
}

/// [`read`] of the hub, that always expects one.
pub async fn receive<T: DeserializeOwned>(
    from: &mut (impl AsyncRead + Unpin),
) -> io::Result<(T, Vec<Vec<u8>>)> {
    let mut start = [0; 12];
    from.read_exact(&mut start).await?;
    let shape = Shape::read(&start)?;
    let mut bytes = vec![0; 8 * shape.blobs];
    from.read_exact(&mut bytes).await?;
    let lengths = shape.lengths(&bytes)?;
    let mut head = vec![0; shape.head];
    from.read_exact(&mut head).await?;
    let mut blobs = Vec::with_capacity(lengths.len());
    for length in lengths {
        let mut blob = vec![0; length];
        from.read_exact(&mut blob).await?;
        blobs.push(blob);
    }
    Ok((serde_json::from_slice(&head)?, blobs))
}

pub fn floats(values: impl IntoIterator<Item = f32>) -> Vec<u8> {
    values.into_iter().flat_map(f32::to_le_bytes).collect()
}

pub fn doubles(values: impl IntoIterator<Item = f64>) -> Vec<u8> {
    values.into_iter().flat_map(f64::to_le_bytes).collect()
}

pub fn read_doubles(bytes: &[u8]) -> io::Result<Vec<f64>> {
    match bytes.as_chunks::<8>() {
        (values, []) => Ok(values.iter().map(|one| f64::from_le_bytes(*one)).collect()),
        _ => Err(invalid("floats")),
    }
}

pub fn read_floats(bytes: &[u8]) -> io::Result<Vec<f32>> {
    match bytes.as_chunks::<4>() {
        (values, []) => Ok(values.iter().map(|one| f32::from_le_bytes(*one)).collect()),
        _ => Err(invalid("floats")),
    }
}
