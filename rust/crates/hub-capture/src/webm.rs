//! The file of a track: Opus in WebM. It can be cut after any of its clusters, and what comes
//! before still plays.

/// What one packet of [`crate::voice`] lasts, in milliseconds.
pub const PACKET: u64 = 20;
/// A block tells its time from the one of its cluster with 16 bits.
const LONGEST: u64 = 30_000;
const NANOSECONDS: u64 = 1_000_000;
/// What a decoder needs before the place where it starts to play.
const PRE_ROLL: u64 = 80 * NANOSECONDS;
const APP: &[u8] = b"Agent Hub";

/// Samples for each second of what Opus gives back.
pub const RATE: u32 = 48_000;

#[derive(Default)]
struct Element(Vec<u8>);

impl Element {
    fn bytes(mut self, id: &[u8], value: &[u8]) -> Self {
        self.0.extend(id);
        #[allow(clippy::cast_possible_truncation)]
        let size = (value.len() as u64) | 1 << 56;
        self.0.extend(size.to_be_bytes());
        self.0.extend(value);
        self
    }

    fn number(self, id: &[u8], value: u64) -> Self {
        self.bytes(id, &value.to_be_bytes())
    }

    fn inside(self, id: &[u8], value: Self) -> Self {
        self.bytes(id, &value.0)
    }
}

/// `skip`: the samples that the encoder adds at the beginning.
fn header(skip: u16) -> Vec<u8> {
    let kind = Element::default()
        .number(&[0x42, 0x86], 1)
        .number(&[0x42, 0xF7], 1)
        .number(&[0x42, 0xF2], 4)
        .number(&[0x42, 0xF3], 8)
        .bytes(&[0x42, 0x82], b"webm")
        .number(&[0x42, 0x87], 4)
        .number(&[0x42, 0x85], 2);
    let info = Element::default()
        .number(&[0x2A, 0xD7, 0xB1], NANOSECONDS)
        .bytes(&[0x4D, 0x80], APP)
        .bytes(&[0x57, 0x41], APP);
    let mut private = b"OpusHead\x01\x01".to_vec();
    private.extend(skip.to_le_bytes());
    private.extend(RATE.to_le_bytes());
    private.extend([0, 0, 0]);
    let audio = Element::default()
        .bytes(&[0xB5], &f64::from(RATE).to_be_bytes())
        .number(&[0x9F], 1);
    let track = Element::default()
        .number(&[0xD7], 1)
        .number(&[0x73, 0xC5], 1)
        .number(&[0x9C], 0)
        .number(&[0x83], 2)
        .bytes(&[0x86], b"A_OPUS")
        .bytes(&[0x63, 0xA2], &private)
        .number(
            &[0x56, 0xAA],
            u64::from(skip) * 1_000_000_000 / u64::from(RATE),
        )
        .number(&[0x56, 0xBB], PRE_ROLL)
        .inside(&[0xE1], audio);
    let mut header = Element::default().inside(&[0x1A, 0x45, 0xDF, 0xA3], kind);
    // The segment does not tell its size: it goes on until the end of the file.
    header.0.extend([0x18, 0x53, 0x80, 0x67]);
    header
        .0
        .extend([0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    let tracks = Element::default().inside(&[0xAE], track);
    header
        .inside(&[0x15, 0x49, 0xA9, 0x66], info)
        .inside(&[0x16, 0x54, 0xAE, 0x6B], tracks)
        .0
}

struct Cluster {
    began: u64,
    inside: Element,
}

pub struct Webm {
    /// What was not taken yet, without the cluster that goes on.
    written: Vec<u8>,
    cluster: Option<Cluster>,
    at: u64,
}

impl Webm {
    pub fn new(skip: u16) -> Self {
        Self {
            written: header(skip),
            cluster: None,
            at: 0,
        }
    }

    pub fn add(&mut self, packet: &[u8]) {
        let at = self.at;
        self.at += PACKET;
        let is_long = |cluster: &Cluster| at - cluster.began > LONGEST;
        if self.cluster.as_ref().is_some_and(is_long) {
            self.close();
        }
        let cluster = self.cluster.get_or_insert_with(|| Cluster {
            began: at,
            inside: Element::default().number(&[0xE7], at),
        });
        #[allow(clippy::cast_possible_truncation)]
        let after = (at - cluster.began) as u16;
        let mut block = vec![0x81];
        block.extend(after.to_be_bytes());
        // It plays without the ones before.
        block.push(0x80);
        block.extend(packet);
        cluster.inside = std::mem::take(&mut cluster.inside).bytes(&[0xA3], &block);
    }

    fn close(&mut self) {
        if let Some(cluster) = self.cluster.take() {
            let closed = Element::default().inside(&[0x1F, 0x43, 0xB6, 0x75], cluster.inside);
            self.written.extend(closed.0);
        }
    }

    /// What was added since the last time, in whole clusters.
    pub fn take(&mut self) -> Vec<u8> {
        self.close();
        std::mem::take(&mut self.written)
    }
}
