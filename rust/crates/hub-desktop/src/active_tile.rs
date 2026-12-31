//! `active-tile.ts`: finds the participant who talks in the picture of a call, by the colored outline
//! of the tile.

/// Red, green, blue and opacity of each point, by rows.
pub struct Picture<'a> {
    pub points: &'a [u8],
    pub width: usize,
    pub height: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tile {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

struct Edge {
    x: usize,
    y: usize,
    end: usize,
}

const EDGES: usize = 500;

type Color = [u8; 3];

impl Picture<'_> {
    fn at(&self, x: usize, y: usize) -> Color {
        let at = 4 * (y * self.width + x);
        match self.points.get(at..at + 3) {
            Some(&[red, green, blue]) => [red, green, blue],
            _ => [0; 3],
        }
    }

    fn is_colored(&self, x: usize, y: usize) -> bool {
        let color = self.at(x, y);
        let most = color.into_iter().max().unwrap_or(0);
        let least = color.into_iter().min().unwrap_or(0);
        most >= 100 && most - least > 55
    }

    fn edges(&self) -> Vec<Edge> {
        let mut edges = Vec::new();
        for y in 1..self.height.saturating_sub(1) {
            let mut x = 1;
            while x + 1 < self.width {
                let inside = || self.is_colored(x, y - 1) && self.is_colored(x, y + 1);
                if self.is_colored(x, y) && !inside() {
                    let (start, first) = (x, self.at(x, y));
                    while x + 1 < self.width && is_similar(first, self.at(x + 1, y)) {
                        x += 1;
                    }
                    if x - start >= 80 && edges.len() < EDGES {
                        edges.push(Edge {
                            x: start,
                            y,
                            end: x,
                        });
                    }
                }
                x += 1;
            }
        }
        edges
    }

    /// The outline goes down along this side, at three heights.
    fn has_side(&self, x: usize, top: usize, height: usize, colors: &[Color]) -> bool {
        [1, 2, 3].into_iter().all(|quarter| {
            // `Math.round` of a quarter of the height.
            let y = top + (height * quarter + 2) / 4;
            (x.saturating_sub(9)..=x + 9)
                .take_while(|x| *x < self.width)
                .any(|x| colors.iter().any(|color| is_similar(*color, self.at(x, y))))
        })
    }
}

fn is_similar(a: Color, b: Color) -> bool {
    let apart = a.into_iter().zip(b).map(|(a, b)| u16::from(a.abs_diff(b)));
    apart.sum::<u16>() < 70
}

/// Several tiles with an outline do not say who talks.
pub fn active_tile(picture: &Picture<'_>) -> Option<Tile> {
    let edges = picture.edges();
    let mut found: Option<Tile> = None;
    for top in &edges {
        for bottom in &edges {
            let width = top.end - top.x;
            let Some(height) = bottom.y.checked_sub(top.y).filter(|height| *height >= 48) else {
                continue;
            };
            if height > width * 2
                || bottom.x.abs_diff(top.x) > 8
                || bottom.end.abs_diff(top.end) > 8
            {
                continue;
            }
            // A shared screen may blur the first row more than the sides.
            let middle = usize::midpoint(top.x, top.end);
            let rows = top.y.saturating_sub(2)..=top.y + 2;
            let colors: Vec<Color> = rows
                .filter(|y| *y < picture.height && picture.is_colored(middle, *y))
                .map(|y| picture.at(middle, y))
                .collect();
            let side = |x: usize| picture.has_side(x, top.y, height, &colors);
            if !side(top.x) || !side(top.end) {
                continue;
            }
            let apart = |found: Tile| {
                found.x.abs_diff(top.x) > 10
                    || found.y.abs_diff(top.y) > 10
                    || found.height.abs_diff(height) > 10
            };
            if found.is_some_and(apart) {
                return None;
            }
            found = Some(Tile {
                x: top.x,
                y: top.y,
                width,
                height,
            });
        }
    }
    found
}
