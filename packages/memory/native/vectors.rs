use std::io::{self, Read, Write};

#[derive(Default)]
struct Index {
    width: usize,
    values: Vec<u8>,
    scales: Vec<f32>,
}

fn number(input: &mut impl Read) -> io::Result<usize> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes) as usize)
}

fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}

// Both operands are signed int8. 16384 * 128 * 128 fits in i32.
fn dot(row: &[u8], query: &[u8]) -> i32 {
    row.iter().zip(query).map(|(&a, &b)| (a as i8 as i32) * (b as i8 as i32)).sum()
}

fn main() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut indexes = [Index::default(), Index::default()];
    loop {
        let mut tag = [0];
        if input.read(&mut tag)? == 0 {
            return Ok(());
        }
        let index = indexes.get_mut(tag[0] as usize).ok_or_else(invalid)?;
        let width = number(&mut input)?;
        let rows = number(&mut input)?;
        let count = number(&mut input)?;
        if !(1..=16384).contains(&width) || rows > (256 << 20) / (width + 4) {
            return Err(invalid());
        }
        if rows != 0 {
            index.width = width;
            index.values = vec![0; rows * width];
            input.read_exact(&mut index.values)?;
            index.scales = Vec::with_capacity(rows);
            for _ in 0..rows {
                let mut bytes = [0; 4];
                input.read_exact(&mut bytes)?;
                index.scales.push(f32::from_le_bytes(bytes));
            }
        }
        if width != index.width || count > index.scales.len() {
            return Err(invalid());
        }
        let mut query = vec![0; width];
        input.read_exact(&mut query)?;
        let mut scores = Vec::with_capacity(count * 4);
        for _ in 0..count {
            let slot = number(&mut input)?;
            let scale = *index.scales.get(slot).ok_or_else(invalid)?;
            let start = slot * width;
            let score = dot(&index.values[start..start + width], &query) as f64 * scale as f64;
            scores.extend_from_slice(&(score as f32).to_le_bytes());
        }
        output.write_all(&scores)?;
        output.flush()?;
    }
}
