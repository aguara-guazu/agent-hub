//! Which pieces of a recording are of the same voice.

use crate::Failure;

/// Seconds that the library takes at once: what it needs grows with the square of them.
const BLOCK: f64 = 240.0;
/// Seconds that it also hears on each side.
const AROUND: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Segment {
    pub span: Span,
    pub speaker: usize,
}

/// What is said without a pause by one voice, or by several at once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Piece {
    pub span: Span,
    /// The speaker, when it is one.
    source: Option<usize>,
    pub overlap: bool,
}

/// How the voice of a piece is.
pub struct Print {
    pub index: usize,
    pub seconds: f64,
    pub embedding: Vec<f64>,
}

pub struct Group {
    pub indices: Vec<usize>,
    pub seconds: f64,
    sum: Vec<f64>,
    pub embedding: Vec<f64>,
}

impl Span {
    fn meets(self, other: Self) -> bool {
        self.start < other.end && self.end > other.start
    }
}

/// Who speaks along `duration`. `block` answers it for the seconds that it is given, counted from
/// the first one, and its speakers are not the ones of another block.
pub fn segments(
    duration: f64,
    speech: Option<&[Span]>,
    mut block: impl FnMut(f64, f64) -> Result<Vec<(f64, f64, i32)>, Failure>,
) -> Result<Vec<Segment>, Failure> {
    let (mut segments, mut speakers) = (Vec::new(), 0);
    let mut start = 0.0;
    while start < duration {
        let own = Span {
            start,
            end: duration.min(start + BLOCK),
        };
        start += BLOCK;
        if speech.is_some_and(|speech| !speech.iter().any(|span| span.meets(own))) {
            continue;
        }
        let from = (own.start - AROUND).max(0.0);
        let to = duration.min(own.end + AROUND);
        if to - from < 1.0 {
            continue;
        }
        let mut known: Vec<(i32, usize)> = Vec::new();
        for (begin, finish, speaker) in block(from, to)? {
            let span = Span {
                start: own.start.max(from + begin),
                end: own.end.min(from + finish),
            };
            if span.end <= span.start {
                continue;
            }
            let found = known.iter().find(|(own, _)| *own == speaker);
            let speaker = match found {
                Some((_, number)) => *number,
                None => {
                    known.push((speaker, speakers));
                    speakers += 1;
                    speakers - 1
                }
            };
            segments.push(Segment { span, speaker });
        }
    }
    Ok(segments)
}

/// Where anybody speaks.
pub fn joined(segments: &[Segment]) -> Vec<Span> {
    let mut spans: Vec<Span> = segments.iter().map(|segment| segment.span).collect();
    spans.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut joined: Vec<Span> = Vec::new();
    for span in spans {
        match joined.last_mut() {
            Some(last) if last.end >= span.start => last.end = last.end.max(span.end),
            _ => joined.push(span),
        }
    }
    joined
}

pub fn pieces(segments: &[Segment], speech: &[Span]) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = Vec::new();
    for span in speech {
        let here = segments.iter().filter(|segment| segment.span.meets(*span));
        let here: Vec<&Segment> = here.collect();
        let within = |time: &f64| *time > span.start && *time < span.end;
        let ends = here
            .iter()
            .flat_map(|segment| [segment.span.start, segment.span.end]);
        let mut cuts = vec![span.start, span.end];
        cuts.extend(ends.filter(within));
        cuts.sort_by(f64::total_cmp);
        cuts.dedup();
        let first = pieces.len();
        for (start, end) in cuts.iter().copied().zip(cuts.iter().copied().skip(1)) {
            let part = Span { start, end };
            let mut speak = here.iter().filter(|segment| segment.span.meets(part));
            let (one, another) = (speak.next(), speak.next());
            let source = one.filter(|_| another.is_none()).map(|one| one.speaker);
            let last = pieces.get_mut(first..).and_then(<[Piece]>::last_mut);
            match last.filter(|last| source.is_some() && last.source == source) {
                Some(last) => last.span.end = end,
                None => pieces.push(Piece {
                    span: part,
                    source,
                    overlap: another.is_some(),
                }),
            }
        }
    }
    pieces
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).fold(0.0, |sum, (a, b)| sum + a * b)
}

fn normalized(values: &[f64]) -> Vec<f64> {
    let norm = dot(values, values).sqrt();
    let norm = if norm == 0.0 { 1.0 } else { norm };
    values.iter().map(|value| value / norm).collect()
}

/// The groups that are being joined, with how alike each two are and the most alike of each one:
/// with an hour of pieces they are millions of products.
struct Joining {
    groups: Vec<Option<Group>>,
    scores: Vec<Vec<f32>>,
    nearest: Vec<Option<(usize, f32)>>,
}

impl Joining {
    fn new(groups: Vec<Group>) -> Self {
        let near = |a: &Group, b: &Group| dot(&a.embedding, &b.embedding) as f32;
        let row = |one: &Group| groups.iter().map(|other| near(one, other)).collect();
        let scores = groups.iter().map(row).collect();
        let mut joining = Self {
            nearest: vec![None; groups.len()],
            scores,
            groups: groups.into_iter().map(Some).collect(),
        };
        for index in 0..joining.groups.len() {
            joining.look(index);
        }
        joining
    }

    fn look(&mut self, index: usize) {
        let row = self.scores.get(index).into_iter().flatten().enumerate();
        let mut nearest: Option<(usize, f32)> = None;
        for ((other, score), group) in row.zip(&self.groups) {
            let most = nearest.map_or(-1.0, |(_, score)| score);
            if other != index && group.is_some() && *score > most {
                nearest = Some((other, *score));
            }
        }
        if let Some(place) = self.nearest.get_mut(index) {
            *place = nearest;
        }
    }

    /// The two most alike, when they are more than `least`.
    fn best(&self, least: f64) -> Option<(usize, usize)> {
        let (mut best, mut most) = (None, least);
        for ((index, nearest), group) in self.nearest.iter().enumerate().zip(&self.groups) {
            let nearest = nearest.filter(|_| group.is_some());
            if let Some((other, score)) = nearest.filter(|(_, score)| f64::from(*score) > most) {
                (best, most) = (Some((index, other)), f64::from(score));
            }
        }
        best
    }

    fn join(&mut self, kept: usize, absorbed: usize) -> Option<()> {
        let other = self.groups.get_mut(absorbed)?.take()?;
        let group = self.groups.get_mut(kept)?.as_mut()?;
        group.indices.extend(other.indices);
        group.seconds += other.seconds;
        for (sum, value) in group.sum.iter_mut().zip(other.sum) {
            *sum += value;
        }
        group.embedding = normalized(&group.sum);
        let embedding = group.embedding.clone();
        for index in 0..self.groups.len() {
            let Some(group) = self.groups.get(index)?.as_ref() else {
                continue;
            };
            let score = dot(&embedding, &group.embedding) as f32;
            *self.scores.get_mut(kept)?.get_mut(index)? = score;
            *self.scores.get_mut(index)?.get_mut(kept)? = score;
        }
        for index in 0..self.groups.len() {
            if self.groups.get(index)?.is_none() {
                continue;
            }
            let score = *self.scores.get(index)?.get(kept)?;
            match self.nearest.get(index)? {
                Some((nearest, most))
                    if index != kept && *nearest != kept && *nearest != absorbed =>
                {
                    if score > *most {
                        *self.nearest.get_mut(index)? = Some((kept, score));
                    }
                }
                _ => self.look(index),
            }
        }
        Some(())
    }
}

/// Joins the two most alike again and again, while they are more than `least`.
pub fn alike(prints: Vec<Print>, least: f64) -> Vec<Group> {
    let alone = |print: Print| {
        let weight = print.seconds.min(10.0);
        Group {
            indices: vec![print.index],
            seconds: print.seconds,
            sum: print.embedding.iter().map(|value| value * weight).collect(),
            embedding: print.embedding,
        }
    };
    let mut joining = Joining::new(prints.into_iter().map(alone).collect());
    while let Some((kept, absorbed)) = joining.best(least) {
        if joining.join(kept, absorbed).is_none() {
            break;
        }
    }
    joining.groups.into_iter().flatten().collect()
}
