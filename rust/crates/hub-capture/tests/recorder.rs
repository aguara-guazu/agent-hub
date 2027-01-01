//! The two tracks of a recording, with sources that say what they are told to.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hub_capture::track::{Input, Line, Source};
use hub_capture::{Inputs, Listener, Recorder};
use hub_desktop::modules::transcriptions::{Capture as _, Track};

const OPUS: usize = 48_000;

#[derive(Default)]
struct Told {
    began: Vec<(Track, f64)>,
    failed: Vec<(Track, String)>,
    audio: Vec<(Track, Vec<u8>)>,
    levels: Vec<[Option<f64>; 2]>,
}

#[derive(Default)]
struct Notes(Mutex<Told>);

impl Listener for Notes {
    fn began(&self, track: Track, at: f64) {
        self.0.lock().unwrap().began.push((track, at));
    }

    fn failed(&self, track: Track, message: String) {
        self.0.lock().unwrap().failed.push((track, message));
    }

    fn audio(&self, track: Track, bytes: Vec<u8>) {
        self.0.lock().unwrap().audio.push((track, bytes));
    }

    fn levels(&self, mic: Option<f64>, system: Option<f64>) {
        self.0.lock().unwrap().levels.push([mic, system]);
    }
}

impl Notes {
    fn file(&self, track: Track) -> Vec<u8> {
        let told = self.0.lock().unwrap();
        let pieces = told.audio.iter().filter(|(of, _)| *of == track);
        pieces.flat_map(|(_, bytes)| bytes.clone()).collect()
    }
}

struct Rate(u32);

impl Source for Rate {
    fn rate(&self) -> Option<u32> {
        Some(self.0)
    }
}

fn tone(rate: u32, from: usize, size: usize) -> Vec<f32> {
    let turn = |at: usize| (at as f32 / rate as f32 * 440.0 * std::f32::consts::TAU).sin();
    (from..from + size).map(|at| turn(at) * 0.3).collect()
}

/// Says a tone in pieces of 20 ms until the time ends, at the pace of a device.
fn plays(rate: u32, lasts: Duration, then: impl Fn(&Line) + Send + Sync + 'static) -> Input {
    let then = Arc::new(then);
    let open = move |line: Line| {
        let then = then.clone();
        std::thread::spawn(move || {
            let piece = rate as usize / 50;
            let began = std::time::Instant::now();
            for turn in 0..lasts.as_millis() as usize / 20 {
                let next = began + Duration::from_millis(20) * (turn as u32 + 1);
                std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
                line.hear(tone(rate, turn * piece, piece));
            }
            then(&line);
            // A device that is silent is still there.
            std::mem::forget(line);
        });
        Ok(Box::new(Rate(rate)) as Box<dyn Source>)
    };
    Input {
        open: Box::new(open),
        waits: false,
    }
}

/// The identifier, the size and where the contents of an element begin.
fn element(file: &[u8], at: usize) -> (u32, Option<usize>, usize) {
    let wide = file[at].leading_zeros() as usize + 1;
    let id = file[at..at + wide].iter();
    let id = id.fold(0_u32, |id, byte| id << 8 | u32::from(*byte));
    let size = u64::from_be_bytes(file[at + wide..at + wide + 8].try_into().unwrap());
    assert_eq!(size >> 56, 1, "the sizes take eight bytes");
    let size = size & 0x00FF_FFFF_FFFF_FFFF;
    let known = (size != 0x00FF_FFFF_FFFF_FFFF).then_some(size as usize);
    (id, known, at + wide + 8)
}

/// The sound of a file, and when each of its packets plays.
fn decoded(file: &[u8]) -> (Vec<f32>, Vec<u64>) {
    let mut decoder = opus::Decoder::new(48_000, opus::Channels::Mono).unwrap();
    let (mut sound, mut times, mut at, mut cluster) = (Vec::new(), Vec::new(), 0, 0);
    while at < file.len() {
        let (id, size, inside) = element(file, at);
        match id {
            // The segment and the clusters are entered.
            0x1853_8067 | 0x1F43_B675 => at = inside,
            0xE7 => {
                cluster = u64::from_be_bytes(file[inside..inside + 8].try_into().unwrap());
                at = inside + 8;
            }
            0xA3 => {
                let end = inside + size.unwrap();
                let after = u16::from_be_bytes([file[inside + 1], file[inside + 2]]);
                times.push(cluster + u64::from(after));
                let mut some = vec![0.0; 5760];
                let made = decoder.decode_float(&file[inside + 4..end], &mut some, false);
                sound.extend(&some[..made.unwrap()]);
                at = end;
            }
            _ => at = inside + size.unwrap(),
        }
    }
    (sound, times)
}

fn loudness(sound: &[f32]) -> f32 {
    (sound.iter().map(|it| it * it).sum::<f32>() / sound.len() as f32).sqrt()
}

/// Without its silences and their edges: a busy computer may hold the thread that plays, and what
/// is left of the tone in a silence goes through zero too.
fn sounding(sound: &[f32]) -> Vec<f32> {
    let pieces: Vec<&[f32]> = sound.chunks(480).collect();
    let around = pieces.windows(3);
    let inside = around.filter(|some| some.iter().all(|piece| loudness(piece) > 0.15));
    inside.flat_map(|some| some[1].to_vec()).collect()
}

/// How many times each second the sound goes up through zero.
fn pitch(sound: &[f32]) -> usize {
    let crossed = |pair: &&[f32]| pair[0] < 0.0 && pair[1] >= 0.0;
    sound.windows(2).filter(crossed).count() * OPUS / sound.len()
}

async fn recorded(mic: Input, system: Input, lasts: Duration) -> Arc<Notes> {
    let notes = Arc::new(Notes::default());
    let recorder = Recorder::with(notes.clone(), Inputs { mic, system });
    recorder.start();
    tokio::time::sleep(lasts).await;
    recorder.stop().await.unwrap();
    notes
}

#[tokio::test]
async fn both_tracks_are_written_as_they_sound() {
    let lasts = Duration::from_millis(6000);
    let mic = plays(44_100, lasts, |_| {});
    let system = plays(48_000, Duration::from_millis(2000), |_| {});
    let notes = recorded(mic, system, Duration::from_millis(6200)).await;

    let told = notes.0.lock().unwrap();
    assert_eq!(told.failed, []);
    let tracks: Vec<Track> = told.began.iter().map(|(track, _)| *track).collect();
    assert!(tracks.len() == 2 && tracks.contains(&Track::Mic) && tracks.contains(&Track::System));
    // One piece each five seconds and what is left at the end.
    let pieces = |of: Track| told.audio.iter().filter(|(track, _)| *track == of).count();
    assert_eq!([pieces(Track::Mic), pieces(Track::System)], [2, 2]);
    // The tone has a root mean square of 0.3 / √2.
    let near = |level: Option<f64>| level.is_some_and(|level| (level - 0.212).abs() < 0.02);
    assert!(
        near(told.levels[0][0]) && near(told.levels[0][1]),
        "{:?}",
        told.levels
    );
    let silent = |level: Option<f64>| level.is_some_and(|level| level < 0.000_01);
    assert!(
        near(told.levels[2][0]) && silent(told.levels[2][1]),
        "{:?}",
        told.levels
    );
    drop(told);

    for track in [Track::Mic, Track::System] {
        let (sound, times) = decoded(&notes.file(track));
        // Without holes, and without a packet out of its place.
        let expected: Vec<u64> = (0..times.len() as u64).map(|turn| turn * 20).collect();
        assert_eq!(times, expected);
        let lasted = sound.len() as f64 / OPUS as f64;
        // The silence of a source is followed from up to a second behind, and a look later.
        let least = match track {
            Track::Mic => 5.4,
            Track::System => 4.9,
        };
        assert!((least..6.5).contains(&lasted), "{track:?}: {lasted}");
        let heard = &sounding(&sound[OPUS / 2..OPUS * 3 / 2]);
        assert!(heard.len() > OPUS / 2, "{}", heard.len());
        assert!((435..=445).contains(&pitch(heard)), "{}", pitch(heard));
        assert!(
            (loudness(heard) - 0.212).abs() < 0.02,
            "{}",
            loudness(heard)
        );
    }
    let (system, _) = decoded(&notes.file(Track::System));
    assert!(loudness(&system[OPUS * 3..OPUS * 4]) < 0.001);
}

/// The place of what is heard is the time when it was, although nothing was heard before.
#[tokio::test]
async fn what_is_heard_later_keeps_its_place() {
    // When each one was opened, and when each of its pieces was said: a thread may wake up late.
    let said: Arc<Mutex<Vec<Vec<Instant>>>> = Arc::default();
    let late = |of: usize| {
        let said = said.clone();
        move |line: Line| {
            said.lock().unwrap()[of].push(Instant::now());
            let said = said.clone();
            std::thread::spawn(move || {
                for wait in [700, 1800] {
                    std::thread::sleep(Duration::from_millis(wait));
                    said.lock().unwrap()[of].push(Instant::now());
                    line.hear(tone(16_000, 0, 3200));
                }
            });
            Ok(Box::new(Rate(16_000)) as Box<dyn Source>)
        }
    };
    said.lock().unwrap().resize(2, Vec::new());
    let mic = Input {
        open: Box::new(late(0)),
        waits: false,
    };
    let system = Input {
        open: Box::new(late(1)),
        waits: true,
    };
    let notes = recorded(mic, system, Duration::from_millis(2900)).await;

    let said = said.lock().unwrap();
    let between = |from: Instant, to: Instant| (to - from).as_secs_f64();
    let first = |sound: &[f32], from: usize| {
        let mut pieces = sound[from..].chunks(480);
        from + 480 * pieces.position(|some| loudness(some) > 0.05).unwrap()
    };
    let near = |at: usize, second: f64| (at as f64 / OPUS as f64 - second).abs() < 0.12;
    let (mic, _) = decoded(&notes.file(Track::Mic));
    // Each piece lasts 0.2 seconds, and it ends when it is said.
    for (from, turn) in [(0, 1), (OPUS, 2)] {
        let at = between(said[0][0], said[0][turn]) - 0.2;
        assert!(near(first(&mic, from), at), "{at} {}", first(&mic, from));
    }
    // The one that waits begins with the first sound, and says so.
    let (system, _) = decoded(&notes.file(Track::System));
    assert!(near(first(&system, 0), 0.0), "{}", first(&system, 0));
    let later = first(&system, OPUS / 2);
    let at = between(said[1][1], said[1][2]);
    assert!(near(later, at), "{at} {later}");
    let told = notes.0.lock().unwrap();
    let began = |of: Track| told.began.iter().find(|(track, _)| *track == of).unwrap().1;
    let apart = began(Track::System) - began(Track::Mic);
    let expected = (between(said[0][0], said[1][1]) - 0.2) * 1000.0;
    assert!((apart - expected).abs() < 120.0, "{expected} {apart}");
}

/// A device that takes long to tell its rate, once.
struct Slow(AtomicUsize);

impl Source for Slow {
    fn rate(&self) -> Option<u32> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 8 {
            std::thread::sleep(Duration::from_millis(2500));
        }
        Some(16_000)
    }
}

/// What was said while nobody was reading keeps its place, and so does all that comes later.
#[tokio::test]
async fn a_thread_that_stops_for_a_while_moves_nothing() {
    let open = move |line: Line| {
        let began = Instant::now();
        std::thread::spawn(move || {
            for turn in 0..350_u32 {
                let next = began + Duration::from_millis(20) * (turn + 1);
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                // A fifth of a second in each one.
                let sounds = turn % 50 < 10;
                let piece = tone(16_000, turn as usize * 320, 320);
                line.hear(if sounds { piece } else { vec![0.0; 320] });
            }
            std::mem::forget(line);
        });
        Ok(Box::new(Slow(AtomicUsize::new(0))) as Box<dyn Source>)
    };
    let mic = Input {
        open: Box::new(open),
        waits: false,
    };
    let system = plays(16_000, Duration::from_millis(100), |_| {});
    let notes = recorded(mic, system, Duration::from_millis(6500)).await;

    let (mic, _) = decoded(&notes.file(Track::Mic));
    let lasted = mic.len() as f64 / OPUS as f64;
    assert!((6.2..6.8).contains(&lasted), "{lasted}");
    for second in 1..6 {
        let around = &mic[OPUS * second - OPUS / 2..OPUS * second + OPUS / 2];
        let mut pieces = around.chunks(480);
        let first = pieces.position(|some| loudness(some) > 0.05);
        let first = first.map(|at| at as f64 / 100.0 - 0.5);
        assert!(
            first.is_some_and(|at| at.abs() < 0.12),
            "{second}: {first:?}"
        );
    }
}

#[tokio::test]
async fn a_device_that_goes_away_is_opened_again() {
    let opened = Arc::new(AtomicUsize::new(0));
    let count = opened.clone();
    let first = plays(48_000, Duration::from_millis(400), |line| {
        line.broken("unplugged".to_owned());
    });
    let second = plays(24_000, Duration::from_secs(12), |_| {});
    let again = move |line| match count.fetch_add(1, Ordering::SeqCst) {
        0 => (first.open)(line),
        1 => Err("not yet".to_owned()),
        _ => (second.open)(line),
    };
    let mic = Input {
        open: Box::new(again),
        waits: false,
    };
    let system = plays(48_000, Duration::from_millis(300), |line| {
        line.broken("gone".to_owned());
    });
    let gone = Arc::new(AtomicUsize::new(0));
    let tries = gone.clone();
    let once = move |line| match tries.fetch_add(1, Ordering::SeqCst) {
        0 => (system.open)(line),
        _ => Err("no device".to_owned()),
    };
    let system = Input {
        open: Box::new(once),
        waits: false,
    };
    let notes = recorded(mic, system, Duration::from_millis(10_800)).await;

    assert_eq!(opened.load(Ordering::SeqCst), 3);
    assert!(gone.load(Ordering::SeqCst) > 25);
    let told = notes.0.lock().unwrap();
    assert_eq!(told.failed, [(Track::System, "gone".to_owned())]);
    drop(told);
    let (mic, _) = decoded(&notes.file(Track::Mic));
    assert!(loudness(&mic[OPUS * 6 / 10..OPUS * 8 / 10]) < 0.001);
    let later = &sounding(&mic[OPUS * 9 / 10..]);
    assert!(later.len() > OPUS / 2, "{}", later.len());
    assert!((435..=445).contains(&pitch(later)), "{}", pitch(later));
    // What came before the end is kept.
    let (system, _) = decoded(&notes.file(Track::System));
    assert!(loudness(&system[OPUS / 10..OPUS / 4]) > 0.1);
}

/// A permission that nobody answers does not keep the recording from ending, and what it gives
/// later is not recorded.
#[tokio::test]
async fn nobody_waits_for_a_permission() {
    let late = |line: Line| {
        std::thread::sleep(Duration::from_millis(1500));
        line.hear(tone(48_000, 0, 4800));
        Ok(Box::new(Rate(48_000)) as Box<dyn Source>)
    };
    let mic = Input {
        open: Box::new(late),
        waits: false,
    };
    let denied = |_: Line| Err("denied".to_owned());
    let system = Input {
        open: Box::new(denied),
        waits: false,
    };
    let notes = Arc::new(Notes::default());
    let recorder = Recorder::with(notes.clone(), Inputs { mic, system });
    recorder.start();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let asked = std::time::Instant::now();
    recorder.stop().await.unwrap();
    assert!(asked.elapsed() < Duration::from_millis(500));
    tokio::time::sleep(Duration::from_millis(1600)).await;
    let told = notes.0.lock().unwrap();
    assert_eq!(told.failed, [(Track::System, "denied".to_owned())]);
    assert!(told.began.is_empty() && told.audio.is_empty());
}

/// All of what was heard is in the file, to the last sample that does not fill a packet or a block of
/// the converter.
#[tokio::test]
async fn the_end_of_a_recording_is_whole() {
    for rate in [44_100, 48_000] {
        let heard = rate + 900;
        let open = move |line: Line| {
            line.hear(tone(rate, 0, heard as usize));
            std::mem::forget(line);
            Ok(Box::new(Rate(rate)) as Box<dyn Source>)
        };
        let mic = Input {
            open: Box::new(open),
            waits: true,
        };
        let system = plays(48_000, Duration::from_millis(20), |_| {});
        let notes = recorded(mic, system, Duration::from_millis(60)).await;

        let (sound, _) = decoded(&notes.file(Track::Mic));
        let expected = heard as usize * OPUS / rate as usize;
        assert!(sound.len() > expected, "{rate}: {} {expected}", sound.len());
        let last = &sound[expected - 480..expected];
        assert!(loudness(last) > 0.1, "{rate}: {}", loudness(last));
    }
}

/// A device that, the second time it is asked its rate, takes long and then answers `then`.
struct Late {
    asked: AtomicUsize,
    then: Option<u32>,
}

impl Source for Late {
    fn rate(&self) -> Option<u32> {
        if self.asked.fetch_add(1, Ordering::SeqCst) == 0 {
            return Some(16_000);
        }
        std::thread::sleep(Duration::from_millis(600));
        self.then
    }
}

/// Says a second of tone at once, while its rate is being asked.
fn says_while_asked(then: Option<u32>) -> Input {
    let opens = AtomicUsize::new(0);
    let open = move |line: Line| {
        // The device that takes its place says nothing.
        if opens.fetch_add(1, Ordering::SeqCst) > 0 {
            std::mem::forget(line);
            return Ok(Box::new(Rate(16_000)) as Box<dyn Source>);
        }
        line.hear(vec![0.0; 320]);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            line.hear(tone(16_000, 0, 16_000));
            std::mem::forget(line);
        });
        Ok(Box::new(Late {
            asked: AtomicUsize::new(0),
            then,
        }) as Box<dyn Source>)
    };
    Input {
        open: Box::new(open),
        waits: false,
    }
}

fn kept(notes: &Notes) -> f64 {
    let (sound, _) = decoded(&notes.file(Track::Mic));
    let pieces = sound.chunks(480).filter(|some| loudness(some) > 0.1);
    pieces.count() as f64 / 100.0
}

#[tokio::test]
async fn what_a_device_said_before_it_ended_is_kept() {
    for then in [None, Some(0)] {
        let system = plays(48_000, Duration::from_millis(20), |_| {});
        let notes = recorded(says_while_asked(then), system, Duration::from_millis(3000)).await;
        assert!(kept(&notes) > 0.95, "{then:?}: {}", kept(&notes));
        assert_eq!(notes.0.lock().unwrap().failed, []);
    }
}

#[tokio::test]
async fn what_was_waiting_when_the_recording_ends_is_kept() {
    let system = plays(48_000, Duration::from_millis(20), |_| {});
    let notes = recorded(
        says_while_asked(Some(16_000)),
        system,
        Duration::from_millis(500),
    )
    .await;
    assert!(kept(&notes) > 0.95, "{}", kept(&notes));
}

#[tokio::test]
async fn a_device_without_a_rate_is_told_as_failed() {
    let open = |_: Line| Ok(Box::new(Rate(0)) as Box<dyn Source>);
    let mic = Input {
        open: Box::new(open),
        waits: false,
    };
    let system = plays(48_000, Duration::from_millis(20), |_| {});
    let notes = recorded(mic, system, Duration::from_millis(200)).await;
    let told = notes.0.lock().unwrap();
    let why = "the device does not tell its rate".to_owned();
    assert_eq!(told.failed, [(Track::Mic, why)]);
}

/// A device that takes longer to let go than a recording waits for its end.
struct Stuck(Duration);

impl Source for Stuck {
    fn rate(&self) -> Option<u32> {
        Some(48_000)
    }
}

impl Drop for Stuck {
    fn drop(&mut self) {
        std::thread::sleep(self.0);
    }
}

#[tokio::test]
async fn what_was_heard_does_not_wait_for_a_device_to_let_go() {
    let open = |line: Line| {
        line.hear(tone(48_000, 0, 48_000));
        std::mem::forget(line);
        Ok(Box::new(Stuck(Duration::from_secs(10))) as Box<dyn Source>)
    };
    let mic = Input {
        open: Box::new(open),
        waits: true,
    };
    let system = plays(48_000, Duration::from_millis(20), |_| {});
    let notes = Arc::new(Notes::default());
    let recorder = Recorder::with(notes.clone(), Inputs { mic, system });
    recorder.start();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(recorder.stop().await, Err("timeout".to_owned()));
    assert!(kept(&notes) > 0.95, "{}", kept(&notes));
}

#[tokio::test]
async fn what_was_heard_is_told_before_a_device_is_opened_again() {
    let opens = AtomicUsize::new(0);
    let open = move |line: Line| {
        if opens.fetch_add(1, Ordering::SeqCst) > 0 {
            // An open that does not answer.
            std::thread::sleep(Duration::from_secs(10));
            return Err("no device".to_owned());
        }
        line.hear(tone(48_000, 0, 48_000));
        line.broken("unplugged".to_owned());
        Ok(Box::new(Rate(48_000)) as Box<dyn Source>)
    };
    let mic = Input {
        open: Box::new(open),
        waits: true,
    };
    let system = plays(48_000, Duration::from_millis(20), |_| {});
    let notes = Arc::new(Notes::default());
    let recorder = Recorder::with(notes.clone(), Inputs { mic, system });
    recorder.start();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(kept(&notes) > 0.95, "{}", kept(&notes));
    assert_eq!(recorder.stop().await, Err("timeout".to_owned()));
}

/// Eight seconds of a tone that sounds half of each one, in pieces of 20 ms. It says nothing from
/// the second `stalls` to three seconds later, and then all that waited at once.
fn talks(stalls: Option<u64>) -> Input {
    let open = move |line: Line| {
        std::thread::spawn(move || {
            let began = Instant::now();
            for turn in 0..400_u32 {
                let mut next = Duration::from_millis(20) * (turn + 1);
                if let Some(at) = stalls.map(Duration::from_secs)
                    && next > at
                {
                    next = next.max(at + Duration::from_secs(3));
                }
                std::thread::sleep((began + next).saturating_duration_since(Instant::now()));
                let sounds = turn % 50 < 25;
                let piece = tone(48_000, turn as usize * 960, 960);
                line.hear(if sounds { piece } else { vec![0.0; 960] });
            }
            std::mem::forget(line);
        });
        Ok(Box::new(Rate(48_000)) as Box<dyn Source>)
    };
    Input {
        open: Box::new(open),
        waits: false,
    }
}

#[tokio::test]
async fn a_burst_after_a_stall_leaves_the_tracks_aligned() {
    let notes = recorded(talks(Some(2)), talks(None), Duration::from_millis(8200)).await;

    let seconds = |track: Track| decoded(&notes.file(track)).0.len() as f64 / OPUS as f64;
    let apart = seconds(Track::Mic) - seconds(Track::System);
    assert!(apart.abs() < 0.25, "{apart}");
    let (sound, _) = decoded(&notes.file(Track::Mic));
    let pieces = sound.chunks(480).filter(|some| loudness(some) > 0.1);
    let sounded = pieces.count() as f64 / 100.0;
    assert!(sounded > 3.9, "{sounded}");
}

#[tokio::test]
async fn a_device_that_takes_seconds_to_come_back_is_still_recorded() {
    let first = plays(48_000, Duration::from_millis(200), |line| {
        line.broken("unplugged".to_owned());
    });
    let second = plays(48_000, Duration::from_secs(1), |_| {});
    let lost = Mutex::new(None);
    let open = move |line| {
        let mut lost = lost.lock().unwrap();
        match *lost {
            None => {
                *lost = Some(Instant::now());
                (first.open)(line)
            }
            Some(at) if at.elapsed() < Duration::from_secs(4) => Err("not yet".to_owned()),
            Some(_) => (second.open)(line),
        }
    };
    let mic = Input {
        open: Box::new(open),
        waits: false,
    };
    let system = plays(48_000, Duration::from_millis(20), |_| {});
    let notes = recorded(mic, system, Duration::from_millis(5600)).await;

    assert_eq!(notes.0.lock().unwrap().failed, []);
    assert!(kept(&notes) > 1.1, "{}", kept(&notes));
}

#[tokio::test]
async fn a_recording_ends_at_once_while_a_device_is_opened_again() {
    let opens = AtomicUsize::new(0);
    let open = move |line: Line| {
        if opens.fetch_add(1, Ordering::SeqCst) > 0 {
            return Err("no device".to_owned());
        }
        line.broken("unplugged".to_owned());
        Ok(Box::new(Rate(48_000)) as Box<dyn Source>)
    };
    let mic = Input {
        open: Box::new(open),
        waits: false,
    };
    let system = plays(48_000, Duration::from_millis(20), |_| {});
    let notes = Arc::new(Notes::default());
    let recorder = Recorder::with(notes.clone(), Inputs { mic, system });
    recorder.start();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let asked = Instant::now();
    recorder.stop().await.unwrap();
    assert!(asked.elapsed() < Duration::from_millis(700));
    assert_eq!(notes.0.lock().unwrap().failed, []);
}
