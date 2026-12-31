//! The windows of the other programs, whose picture each system gives in its own way.

use std::sync::LazyLock;

use regress::Regex;

use super::view::Frame;
use crate::BoxFuture;

/// The longest side of a picture of a window.
pub const LONGEST_SIDE: usize = 1920;

/// The calls of Google Meet, which the Hub reads from the Calendar.
static MEET: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let source = r"meet\.google\.com|google meet|^meet\s*[-–]\s*[a-z]{3}-[a-z]{4}-[a-z]{3}";
    Regex::with_flags(source, "i").ok()
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub id: u64,
    pub title: String,
}

/// The system does not give the windows or the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unavailable;

/// The windows of the other programs: the ones of the app are never among them.
pub trait Screens: Send + Sync {
    fn windows(&self) -> BoxFuture<'_, Result<Vec<Window>, Unavailable>>;
    /// The picture of one window, also while another one covers it.
    fn picture(&self, id: u64) -> BoxFuture<'_, Result<Frame, Unavailable>>;
}

/// The windows among which the person chooses.
#[must_use]
pub fn offered(mut windows: Vec<Window>) -> Vec<Window> {
    let is_meet = |title: &str| MEET.as_ref().is_some_and(|meet| meet.find(title).is_some());
    windows.retain(|window| !is_meet(&window.title));
    windows
}

/// Sides that fit in [`LONGEST_SIDE`], with the same shape.
#[must_use]
pub fn fitted(width: usize, height: usize) -> (usize, usize) {
    let step = width.max(height).div_ceil(LONGEST_SIDE).max(1);
    (width.div_ceil(step), height.div_ceil(step))
}

/// Rows of `stride` bytes with blue, green, red and one byte that is not read, as `x11-speaker-window.py`
/// takes them: one point of each square that does not fit.
#[must_use]
pub fn from_bgrx(data: &[u8], width: usize, height: usize, stride: usize) -> Option<Frame> {
    let row = width.checked_mul(4)?;
    let needed = stride
        .checked_mul(height.checked_sub(1)?)?
        .checked_add(row)?;
    if width == 0 || stride < row || data.len() < needed {
        return None;
    }
    let step = width.max(height).div_ceil(LONGEST_SIDE);
    let (out_width, out_height) = fitted(width, height);
    let mut points = Vec::with_capacity(4 * out_width * out_height);
    for y in (0..height).step_by(step) {
        let line = data.get(y * stride..y * stride + row)?;
        for &[blue, green, red, _] in line.as_chunks::<4>().0.iter().step_by(step) {
            points.extend([red, green, blue, 255]);
        }
    }
    Some(Frame {
        points,
        width: out_width,
        height: out_height,
    })
}
