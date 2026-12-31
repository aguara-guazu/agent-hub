//! The recording tells the reader of names how loud the others are, and ends it with itself.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_capture::track::{Input, Line, Source};
use hub_capture::{Inputs, Listener, Recorder};
use hub_desktop::BoxFuture;
use hub_desktop::i18n::{Language, Texts};
use hub_desktop::modules::transcriptions::speakers::reader::Unreadable;
use hub_desktop::modules::transcriptions::speakers::screens::{Screens, Unavailable, Window};
use hub_desktop::modules::transcriptions::speakers::session::{
    Choice, Chooser, Heard, Names, Parts, ReadsNames,
};
use hub_desktop::modules::transcriptions::speakers::view::{Frame, Region};
use hub_desktop::modules::transcriptions::{Capture as _, Source as From, Track};
use hub_memory::cancel::Cancel;

#[derive(Default)]
struct World {
    told: Mutex<Vec<String>>,
    closed: AtomicBool,
}

impl Screens for World {
    fn windows(&self) -> BoxFuture<'_, Result<Vec<Window>, Unavailable>> {
        Box::pin(async {
            Ok(vec![Window {
                id: 1,
                title: "Zoom Meeting".to_owned(),
            }])
        })
    }

    fn picture(&self, _: u64) -> BoxFuture<'_, Result<Frame, Unavailable>> {
        Box::pin(async {
            Ok(Frame {
                points: vec![90; 100 * 50 * 4],
                width: 100,
                height: 50,
            })
        })
    }
}

impl Chooser for World {
    fn choose(&self, windows: Vec<Window>) -> BoxFuture<'_, Choice> {
        Box::pin(async move {
            Choice::Window {
                id: windows[0].id,
                marks: false,
            }
        })
    }

    fn mark(&self, _: Frame) -> BoxFuture<'_, Option<Region>> {
        Box::pin(async { None })
    }

    fn open(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

impl ReadsNames for World {
    fn read<'a>(
        &'a self,
        _: &'a [u8],
        _: bool,
        _: &'a Cancel,
    ) -> BoxFuture<'a, Result<Option<String>, Unreadable>> {
        Box::pin(async { Ok(Some("Ana".to_owned())) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async { self.closed.store(true, Ordering::SeqCst) })
    }
}

impl Heard for World {
    fn name(&self, _: i64, name: String) {
        self.told.lock().unwrap().push(name);
    }

    fn unreadable(&self) {
        self.told.lock().unwrap().push("unreadable".to_owned());
    }

    fn readable(&self) {
        self.told.lock().unwrap().push("readable".to_owned());
    }
}

struct Deaf;

impl Listener for Deaf {
    fn began(&self, _: Track, _: f64) {}
    fn failed(&self, _: Track, _: String) {}
    fn audio(&self, _: Track, _: Vec<u8>) {}
    fn levels(&self, _: Option<f64>, _: Option<f64>) {}
}

struct Rate;

impl Source for Rate {
    fn rate(&self) -> Option<u32> {
        Some(48_000)
    }
}

impl World {
    /// Until it was told `what`, however slow the computer is.
    async fn hears(&self, what: &[&str]) {
        let told = || self.told.lock().unwrap().clone();
        for _ in 0..1_000 {
            if told().len() >= what.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(told(), what);
    }
}

/// Says the same sample in pieces of 20 ms for longer than the recording.
fn says(sample: f32) -> Input {
    let open = move |line: Line| {
        std::thread::spawn(move || {
            for _ in 0..1_000 {
                std::thread::sleep(Duration::from_millis(20));
                line.hear(vec![sample; 960]);
            }
        });
        Ok(Box::new(Rate) as Box<dyn Source>)
    };
    Input {
        open: Box::new(open),
        waits: false,
    }
}

fn recorder(world: &Arc<World>, mic: f32, system: f32) -> Recorder {
    let names = Names::new(Parts {
        screens: world.clone(),
        chooser: world.clone(),
        reader: world.clone(),
        heard: world.clone(),
        texts: Arc::new(Texts::new(Language::En)),
        now: Arc::new(|| {
            let gone = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            i64::try_from(gone.unwrap().as_millis()).unwrap()
        }),
    });
    let inputs = Inputs {
        mic: says(mic),
        system: says(system),
    };
    Recorder::with(Arc::new(Deaf), inputs).naming(names)
}

#[tokio::test]
async fn the_voice_of_the_others_has_the_names_read() {
    let world = Arc::new(World::default());
    let recorder = recorder(&world, 0.0, 0.5);
    recorder.start();
    world.hears(&["readable"]).await;
    recorder.read_names(From::Window).await.unwrap();
    world.hears(&["readable", "Ana"]).await;
    // A voice that goes on has a picture that does not change read once.
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(*world.told.lock().unwrap(), ["readable", "Ana"]);
    recorder.stop().await.unwrap();
    assert!(world.closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn the_voice_of_who_records_reads_nothing() {
    let world = Arc::new(World::default());
    let recorder = recorder(&world, 0.5, 0.0);
    recorder.start();
    recorder.read_names(From::Window).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(*world.told.lock().unwrap(), Vec::<String>::new());
    recorder.close();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(world.closed.load(Ordering::SeqCst));
}
