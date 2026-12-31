//! `speaker-view.ts` without a page: when a picture of the call is taken and which part of it is
//! read.

use crate::active_tile::{Picture, active_tile};

/// What a picture to be read may weigh, how old it may be and how many points it may have.
pub const MOST_BYTES: usize = 3_000_000;
pub const MOST_AGE: i64 = 15_000;
pub const MOST_POINTS: u64 = 6_000_000;

/// Above this the others are talking.
const HEARD: f64 = 0.001;
const AFTER_ONSET: i64 = 150;
const AFTER_PICTURE: i64 = 900;
/// A label that did not change is read again after this.
const AGAIN_AFTER: i64 = 10_000;
const WIDEST: usize = 900;

/// Red, green, blue and opacity of each point, by rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub points: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

/// The part that the person marked, as fractions of the sides of the picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// What is to be read. A `tile` is the label of one participant.
#[derive(Debug, PartialEq, Eq)]
pub struct Sample {
    pub picture: Frame,
    pub tile: bool,
}

impl Region {
    /// The rectangle between two corners, in fractions of a picture of `width` by `height` points;
    /// `None` when it is too small or too tall to be the name of who speaks.
    #[must_use]
    pub fn dragged(from: (f64, f64), to: (f64, f64), width: usize, height: usize) -> Option<Self> {
        let inside = |at: f64| at.clamp(0.0, 1.0);
        let (from, to) = (
            (inside(from.0), inside(from.1)),
            (inside(to.0), inside(to.1)),
        );
        let region = Self {
            x: from.0.min(to.0),
            y: from.1.min(to.1),
            width: (to.0 - from.0).abs(),
            height: (to.1 - from.1).abs(),
        };
        #[allow(clippy::cast_precision_loss)]
        let small = region.width * (width as f64) < 16.0 || region.height * (height as f64) < 8.0;
        (!small && region.height <= 0.35).then_some(region)
    }
}

/// A rectangle of a picture, in its points.
#[derive(Clone, Copy)]
struct Part {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// JavaScript's `Math.round` of a number that is not negative, as a side of a picture.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn round(value: f64) -> usize {
    (value + 0.5).floor() as usize
}

#[allow(clippy::cast_precision_loss)]
fn float(value: usize) -> f64 {
    value as f64
}

/// The color between the four points around `(x, y)`; transparent outside the picture.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn color(of: &Frame, x: f64, y: f64) -> [u8; 4] {
    if x <= -0.5 || y <= -0.5 || x >= float(of.width) - 0.5 || y >= float(of.height) - 0.5 {
        return [0; 4];
    }
    let (x, y) = (x.max(0.0), y.max(0.0));
    let (left, top) = (x.floor() as usize, y.floor() as usize);
    let (right, bottom) = ((left + 1).min(of.width - 1), (top + 1).min(of.height - 1));
    let (across, down) = (x.fract(), y.fract());
    let at = |x: usize, y: usize, band: usize| {
        f64::from(*of.points.get(4 * (y * of.width + x) + band).unwrap_or(&0))
    };
    std::array::from_fn(|band| {
        let above = at(left, top, band) * (1.0 - across) + at(right, top, band) * across;
        let below = at(left, bottom, band) * (1.0 - across) + at(right, bottom, band) * across;
        (above * (1.0 - down) + below * down).round() as u8
    })
}

/// `part` of `of` drawn over a whole picture of `width` by `height`.
fn draw(of: &Frame, part: Part, width: usize, height: usize) -> Frame {
    let across = part.width / float(width);
    let down = part.height / float(height);
    let mut points = Vec::with_capacity(4 * width * height);
    for y in 0..height {
        let from_y = part.y + (float(y) + 0.5) * down - 0.5;
        for x in 0..width {
            let from_x = part.x + (float(x) + 0.5) * across - 0.5;
            points.extend(color(of, from_x, from_y));
        }
    }
    Frame {
        points,
        width,
        height,
    }
}

/// Changes when the label does, without keeping it.
fn signature(points: &[u8]) -> u32 {
    points
        .iter()
        .step_by(16)
        .fold(2_166_136_261, |signature, point| {
            (signature ^ u32::from(point >> 4)).wrapping_mul(16_777_619)
        })
}

/// What was last heard and read of one window.
#[derive(Default)]
pub struct View {
    last: i64,
    last_read: i64,
    signature: u32,
    talking: bool,
    region: Option<Region>,
}

impl View {
    /// Whether a picture is to be taken now, with the others at `level`. It is told of every level,
    /// also while not `ready` to take one.
    pub fn heard(&mut self, level: f64, now: i64, ready: bool) -> bool {
        let active = level > HEARD;
        let onset = active && !self.talking;
        self.talking = active;
        let wait = if onset { AFTER_ONSET } else { AFTER_PICTURE };
        if !active || !ready || now - self.last < wait {
            return false;
        }
        self.last = now;
        if onset {
            self.last_read = 0;
        }
        true
    }

    pub fn mark(&mut self, region: Region) {
        self.region = Some(region);
    }

    /// The window is no longer looked at.
    pub fn stop(&mut self) {
        self.region = None;
        self.talking = false;
        self.last_read = 0;
    }

    /// The part to read of a picture taken at `at`; `None` while it shows what was already read.
    pub fn inspect(&mut self, frame: &Frame, at: i64) -> Option<Sample> {
        if frame.width == 0 || frame.height == 0 {
            return None;
        }
        let width = frame.width.min(WIDEST);
        let scale = float(frame.width) / float(width);
        let height = round(float(frame.height) / scale).max(1);
        let whole = Part {
            x: 0.0,
            y: 0.0,
            width: float(frame.width),
            height: float(frame.height),
        };
        let shown = match width == frame.width && height == frame.height {
            true => frame.clone(),
            false => draw(frame, whole, width, height),
        };
        let tile = active_tile(&Picture {
            points: &shown.points,
            width,
            height,
        });
        let picture = if let Some(region) = self.region {
            let part = Part {
                x: region.x * float(frame.width),
                y: region.y * float(frame.height),
                width: (region.width * float(frame.width)).max(1.0),
                height: (region.height * float(frame.height)).max(1.0),
            };
            let width = round(part.width * 2.0).min(WIDEST);
            let height = round(part.height * 2.0).min(256);
            draw(frame, part, width, height)
        } else if let Some(tile) = tile {
            let label = round(float(tile.height) / 3.0).min(52);
            let width = round(float(tile.width) * scale * 0.9).min(640);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let height = (float(label) * scale).ceil() as usize;
            let part = Part {
                x: float(tile.x + 3) * scale,
                y: (float(tile.y + tile.height) - float(label) - 5.0) * scale,
                width: float(width),
                height: float(height),
            };
            draw(frame, part, width, height)
        } else {
            shown
        };
        let signature = signature(&picture.points);
        if signature == self.signature && at - self.last_read < AGAIN_AFTER {
            return None;
        }
        self.signature = signature;
        self.last_read = at;
        Some(Sample {
            picture,
            tile: tile.is_some() || self.region.is_some(),
        })
    }
}
