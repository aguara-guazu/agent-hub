//! One track of a recording, in its own thread: what a source hears is written at the moment that
//! it was heard, so that the two tracks stay aligned.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hub_desktop::modules::transcriptions::Track;
use tokio::sync::oneshot;

use crate::Listener;
use crate::voice::Voice;

const TICK: Duration = Duration::from_millis(100);
const PLAYED_FOR: Duration = Duration::from_millis(300);
/// `CHUNK_MS` of 1.0.3: what a cut of the computer may lose.
const CUT_EVERY: Duration = Duration::from_secs(5);
/// In seconds. What arrives later than this was not late: nothing was heard before it.
const JITTER: f64 = 0.25;
/// A source that hears nothing, as the one of Windows while nothing plays, is followed from behind.
const FOLLOWED_AFTER: f64 = 1.0;
const FOLLOWED_FROM: f64 = 0.5;
/// The peak under which a piece is silence: -50 dBFS, over the hiss of an idle microphone and
/// under soft speech.
const QUIET: f32 = 0.003;
/// For how long a device is opened again after it goes away, or another one takes its place.
const OPEN_FOR: Duration = Duration::from_secs(10);
const TRY_EVERY: Duration = Duration::from_millis(300);
/// A device that worked for less than this did not work.
const WORKS_AFTER: Duration = Duration::from_secs(2);

/// What is open. It stops when it is dropped.
pub trait Source {
    /// How many samples each second has; `None` once another device should be heard instead.
    fn rate(&self) -> Option<u32>;
}

enum Said {
    Heard(Instant, Vec<f32>),
    Broken(String),
}

/// Where a source tells what it hears. It never waits.
#[derive(Clone)]
pub struct Line(Sender<Said>);

impl Line {
    /// One channel, from -1 to 1. The last of them was heard now.
    pub fn hear(&self, samples: Vec<f32>) {
        // Without anybody who listens the track ended.
        let _ = self.0.send(Said::Heard(Instant::now(), samples));
    }

    pub fn broken(&self, why: String) {
        let _ = self.0.send(Said::Broken(why));
    }
}

pub type Open = Box<dyn Fn(Line) -> Result<Box<dyn Source>, String> + Send>;

pub struct Input {
    pub open: Open,
    /// The track begins with the first thing that is heard, and not when the source opens.
    pub waits: bool,
}

/// What the threads of a recording share.
#[derive(Default)]
pub struct Shared {
    pub stopping: AtomicBool,
    /// The loudest moment of each track since it was read; `None` before it opens.
    levels: Mutex<[Option<f64>; 2]>,
    /// The last level of what the computer played, and when it was measured.
    played: Mutex<Option<(Instant, f64)>>,
}

impl Shared {
    fn level(&self, track: Track, level: f64) {
        let mut levels = self.levels.lock().unwrap_or_else(PoisonError::into_inner);
        let known = &mut levels[track as usize];
        *known = Some(known.unwrap_or_default().max(level));
        if matches!(track, Track::System) {
            *self.played.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((Instant::now(), level));
        }
    }

    /// Zero once nothing was measured for a while: a level covers 100 ms of sound, that do not
    /// arrive at an exact pace.
    pub fn played(&self) -> f64 {
        let played = *self.played.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = played.filter(|(at, _)| at.elapsed() < PLAYED_FOR);
        fresh.map_or(0.0, |(_, level)| level)
    }

    /// Of the microphone and of the system.
    pub fn take_levels(&self) -> [Option<f64>; 2] {
        let mut levels = self.levels.lock().unwrap_or_else(PoisonError::into_inner);
        let next = levels.map(|level| level.map(|_| 0.0));
        std::mem::replace(&mut *levels, next)
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }
}

pub struct Running {
    /// Until then a permission may be waiting for the person, and nobody waits for it.
    pub opened: Arc<AtomicBool>,
    /// Told once its last audio was.
    pub ended: oneshot::Receiver<()>,
}

/// Records until `shared` says to stop.
pub fn record(
    track: Track,
    input: Input,
    listener: Arc<dyn Listener>,
    shared: Arc<Shared>,
) -> Running {
    let opened = Arc::new(AtomicBool::new(false));
    let (tell, ended) = oneshot::channel();
    let worker = Worker {
        track,
        input,
        listener: listener.clone(),
        shared,
        opened: opened.clone(),
    };
    let thread = std::thread::Builder::new().name(format!("record {}", track.name()));
    let spawned = thread.spawn(move || {
        if let Err(error) = worker.run() {
            worker.listener.failed(track, error);
        }
        drop(worker);
        let _ = tell.send(());
    });
    if let Err(error) = spawned {
        listener.failed(track, error.to_string());
    }
    Running { opened, ended }
}

struct Worker {
    track: Track,
    input: Input,
    listener: Arc<dyn Listener>,
    shared: Arc<Shared>,
    opened: Arc<AtomicBool>,
}

struct Opened {
    source: Box<dyn Source>,
    said: Receiver<Said>,
    rate: u32,
    at: Instant,
}

/// What was recorded, with its clock.
struct Take {
    voice: Voice,
    began: Instant,
    /// How much of the track is written, in seconds.
    written: f64,
    cut: Instant,
    /// Ahead of the clock by more than [`JITTER`], and not back with it yet.
    is_early: bool,
}

impl Take {
    fn hear(&mut self, at: Instant, samples: &[f32], rate: u32) -> Result<(), String> {
        let lasts = seconds(samples.len(), rate);
        let missing = at.saturating_duration_since(self.began).as_secs_f64() - lasts - self.written;
        if missing > JITTER {
            self.silence(missing, rate)?;
        }
        // After a burst, or with a fast device, silence is left out until the track is on time.
        self.is_early = missing < -JITTER || (self.is_early && missing < 0.0);
        if self.is_early && samples.iter().all(|it| it.abs() < QUIET) {
            return Ok(());
        }
        self.written += lasts;
        self.voice.hear(samples, rate)
    }

    /// What a source said before it stopped.
    fn rest(&mut self, said: &Receiver<Said>, rate: u32) -> Result<(), String> {
        while let Ok(said) = said.try_recv() {
            if let Said::Heard(at, samples) = said {
                self.hear(at, &samples, rate)?;
            }
        }
        Ok(())
    }

    fn silence(&mut self, lasts: f64, rate: u32) -> Result<(), String> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let mut missing = (lasts * f64::from(rate)) as usize;
        self.written += seconds(missing, rate);
        let second = vec![0.0; rate as usize];
        while missing > 0 {
            let some = missing.min(second.len());
            self.voice.hear(&second[..some], rate)?;
            missing -= some;
        }
        Ok(())
    }

    fn follow(&mut self, now: Instant, rate: u32) -> Result<(), String> {
        let missing = now.saturating_duration_since(self.began).as_secs_f64() - self.written;
        match missing > FOLLOWED_AFTER {
            true => self.silence(missing - FOLLOWED_FROM, rate),
            false => Ok(()),
        }
    }
}

/// The first two channels in one: an interface of music may have a microphone in one of many.
pub fn mono(samples: &[f32], channels: usize) -> Vec<f32> {
    let heard = channels.min(2);
    #[allow(clippy::cast_precision_loss)]
    let share = 1.0 / heard as f32;
    let frames = samples.chunks_exact(channels);
    frames
        .map(|frame| frame[..heard].iter().sum::<f32>() * share)
        .collect()
}

#[allow(clippy::cast_precision_loss)]
fn seconds(samples: usize, rate: u32) -> f64 {
    samples as f64 / f64::from(rate)
}

impl Worker {
    fn open(&self) -> Result<Opened, String> {
        let (tell, said) = channel();
        let source = (self.input.open)(Line(tell))?;
        let rate = source.rate().filter(|rate| *rate > 0);
        Ok(Opened {
            rate: rate.ok_or("the device does not tell its rate")?,
            source,
            said,
            at: Instant::now(),
        })
    }

    fn begin(&self, began: Instant) -> Result<Take, String> {
        let voice = Voice::new()?;
        let at = SystemTime::now().duration_since(UNIX_EPOCH);
        let at = at.unwrap_or_default().saturating_sub(began.elapsed());
        #[allow(clippy::cast_precision_loss)]
        self.listener.began(self.track, at.as_millis() as f64);
        self.shared.level(self.track, 0.0);
        Ok(Take {
            voice,
            began,
            written: 0.0,
            cut: Instant::now(),
            is_early: false,
        })
    }

    fn run(&self) -> Result<(), String> {
        let mut opened = self.open()?;
        self.opened.store(true, Ordering::SeqCst);
        if self.shared.is_stopping() {
            return Ok(());
        }
        let mut take = None;
        if !self.input.waits {
            take = Some(self.begin(Instant::now())?);
        }
        let heard = self.listen(&mut opened, &mut take);
        let Some(mut take) = take else {
            return heard;
        };
        // The file ends before the device closes: closing one may not answer.
        take.rest(&opened.said, opened.rate)?;
        self.tell(take.voice.end()?);
        drop(opened.source);
        heard
    }

    /// Tells all that was heard so far: opening a device may not answer.
    fn flush(&self, take: &mut Take, said: &Receiver<Said>, rate: u32) -> Result<(), String> {
        take.rest(said, rate)?;
        take.cut = Instant::now();
        self.tell(take.voice.take());
        Ok(())
    }

    fn tell(&self, audio: Vec<u8>) {
        if !audio.is_empty() {
            self.listener.audio(self.track, audio);
        }
    }

    fn listen(&self, opened: &mut Opened, take: &mut Option<Take>) -> Result<(), String> {
        let mut looked = Instant::now();
        // Since when there is no device that works.
        let mut without = None;
        while !self.shared.is_stopping() {
            let mut lost = None;
            match opened.said.recv_timeout(TICK) {
                Ok(Said::Heard(at, samples)) => {
                    let lasts = Duration::from_secs_f64(seconds(samples.len(), opened.rate));
                    let take = match take {
                        Some(take) => take,
                        None => take.insert(self.begin(at.checked_sub(lasts).unwrap_or(at))?),
                    };
                    take.hear(at, &samples, opened.rate)?;
                }
                Ok(Said::Broken(why)) => lost = Some(why),
                // Only then: what is still in the queue was heard at a time of its own.
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(take) = take {
                        take.follow(Instant::now(), opened.rate)?;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => lost = Some("device ended".to_owned()),
            }
            if looked.elapsed() >= TICK {
                looked = Instant::now();
                match opened.source.rate() {
                    Some(rate) if rate > 0 => opened.rate = rate,
                    _ => lost = lost.or_else(|| Some("device ended".to_owned())),
                }
            }
            if let Some(why) = lost {
                if let Some(take) = take {
                    self.flush(take, &opened.said, opened.rate)?;
                }
                if opened.at.elapsed() > WORKS_AFTER {
                    without = None;
                }
                self.open_again(opened, why, *without.get_or_insert_with(Instant::now))?;
            }
            if let Some(take) = take {
                if let Some(level) = take.voice.loudest() {
                    self.shared.level(self.track, level);
                }
                if take.cut.elapsed() >= CUT_EVERY {
                    take.cut = Instant::now();
                    self.tell(take.voice.take());
                }
            }
        }
        Ok(())
    }

    /// The time without a device stays as silence.
    fn open_again(&self, opened: &mut Opened, why: String, since: Instant) -> Result<(), String> {
        while since.elapsed() < OPEN_FOR {
            std::thread::sleep(TRY_EVERY);
            if self.shared.is_stopping() {
                return Ok(());
            }
            if let Ok(again) = self.open() {
                *opened = again;
                return Ok(());
            }
        }
        Err(why)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fast_device_stays_with_the_clock() {
        let began = Instant::now();
        let mut take = Take {
            voice: Voice::new().expect("encoder"),
            began,
            written: 0.0,
            cut: began,
            is_early: false,
        };
        let (voice, silence) = ([0.3; 4800], [0.0; 4800]);
        // Half an hour in pieces of 100 ms, as far ahead as three hours of a device 100 ppm fast.
        for turn in 1..=18_000_u32 {
            let at = began + Duration::from_secs_f64(f64::from(turn) * 0.1 * 0.999_4);
            let piece = if turn % 10 < 7 { &voice } else { &silence };
            take.hear(at, piece, 48_000).expect("heard");
            if turn % 50 == 0 {
                take.voice.take();
            }
        }
        let ahead = take.written - 1_800.0 * 0.999_4;
        assert!(ahead.abs() <= JITTER, "{ahead}");
    }
}
