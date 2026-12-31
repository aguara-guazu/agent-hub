//! What a recording does with the names, with a system, a person and a reader of the test. Every
//! name, window and picture is invented.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_desktop::BoxFuture;
use hub_desktop::i18n::{Language, Texts};
use hub_desktop::modules::transcriptions::Source;
use hub_desktop::modules::transcriptions::speakers::reader::Unreadable;
use hub_desktop::modules::transcriptions::speakers::screens::{Screens, Unavailable, Window};
use hub_desktop::modules::transcriptions::speakers::session::{
    Choice, Chooser, Heard, Names, Parts, ReadsNames,
};
use hub_desktop::modules::transcriptions::speakers::view::{Frame, Region};
use hub_memory::cancel::Cancel;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

#[derive(Default)]
struct World {
    now: AtomicI64,
    told: Mutex<Vec<String>>,
    choice: Mutex<Option<Choice>>,
    region: Mutex<Option<Region>>,
    offered: Mutex<Vec<String>>,
    titles: Mutex<Vec<&'static str>>,
    /// The shade of the next picture; none when the window is gone.
    shade: Mutex<Option<u8>>,
    pictures: AtomicUsize,
    reads: Mutex<Vec<(usize, bool)>>,
    answer: Mutex<Option<Result<Option<&'static str>, Unreadable>>>,
    slow: AtomicBool,
    closed: AtomicBool,
    opened: Mutex<Vec<String>>,
    /// The person does not answer what window.
    waits: AtomicBool,
    /// What was asked was dropped.
    left: Arc<AtomicBool>,
    /// The system does not open the page of the tab.
    refuses: AtomicBool,
}

struct Left(Arc<AtomicBool>);

impl Drop for Left {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl World {
    fn told(&self) -> Vec<String> {
        std::mem::take(&mut *self.told.lock().unwrap())
    }

    fn reads(&self) -> Vec<(usize, bool)> {
        std::mem::take(&mut *self.reads.lock().unwrap())
    }
}

impl Screens for World {
    fn windows(&self) -> BoxFuture<'_, Result<Vec<Window>, Unavailable>> {
        let titles = self.titles.lock().unwrap().clone();
        let windows = titles.into_iter().enumerate().map(|(id, title)| Window {
            id: id as u64,
            title: title.to_owned(),
        });
        Box::pin(async move { Ok(windows.collect()) })
    }

    fn picture(&self, _: u64) -> BoxFuture<'_, Result<Frame, Unavailable>> {
        let shade = *self.shade.lock().unwrap();
        self.pictures.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let shade = shade.ok_or(Unavailable)?;
            Ok(Frame {
                points: vec![shade; 4 * 100 * 50],
                width: 100,
                height: 50,
            })
        })
    }
}

impl Chooser for World {
    fn choose(&self, windows: Vec<Window>) -> BoxFuture<'_, Choice> {
        *self.offered.lock().unwrap() = windows.into_iter().map(|window| window.title).collect();
        let choice = self.choice.lock().unwrap().unwrap_or(Choice::Nothing);
        let left = self
            .waits
            .load(Ordering::SeqCst)
            .then(|| Left(self.left.clone()));
        Box::pin(async move {
            if left.is_some() {
                std::future::pending::<()>().await;
            }
            choice
        })
    }

    fn mark(&self, _: Frame) -> BoxFuture<'_, Option<Region>> {
        let region = *self.region.lock().unwrap();
        Box::pin(async move { region })
    }

    fn open(&self, url: &str) -> Result<(), String> {
        self.opened.lock().unwrap().push(url.to_owned());
        match self.refuses.load(Ordering::SeqCst) {
            true => Err("refused".to_owned()),
            false => Ok(()),
        }
    }
}

impl ReadsNames for World {
    fn read<'a>(
        &'a self,
        picture: &'a [u8],
        tile: bool,
        _: &'a Cancel,
    ) -> BoxFuture<'a, Result<Option<String>, Unreadable>> {
        let width = u32::from_be_bytes(picture[16..20].try_into().unwrap());
        self.reads.lock().unwrap().push((width as usize, tile));
        let answer = self.answer.lock().unwrap().unwrap_or(Ok(None));
        let slow = self.slow.load(Ordering::SeqCst);
        Box::pin(async move {
            if slow {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            answer.map(|name| name.map(str::to_owned))
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.closed.store(true, Ordering::SeqCst);
        Box::pin(async {})
    }
}

impl Heard for World {
    fn name(&self, at: i64, name: String) {
        self.told.lock().unwrap().push(format!("{at} {name}"));
    }

    fn unreadable(&self) {
        self.told.lock().unwrap().push("unreadable".to_owned());
    }

    fn readable(&self) {
        self.told.lock().unwrap().push("readable".to_owned());
    }
}

fn world() -> (Arc<World>, Arc<Names>) {
    let world = Arc::new(World::default());
    *world.titles.lock().unwrap() = vec!["Zoom Meeting", "Meet - abc-defg-hij", "Notas"];
    *world.shade.lock().unwrap() = Some(10);
    *world.answer.lock().unwrap() = Some(Ok(Some("Ana")));
    let clock = world.clone();
    let names = Names::new(Parts {
        screens: world.clone(),
        chooser: world.clone(),
        reader: world.clone(),
        heard: world.clone(),
        texts: Arc::new(Texts::new(Language::Es)),
        now: Arc::new(move || clock.now.load(Ordering::SeqCst)),
    });
    (world, names)
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(30)).await;
}

/// The others talk at `now`.
async fn talk(world: &World, names: &Names, now: i64) {
    world.now.store(now, Ordering::SeqCst);
    names.level(0.5);
    settle().await;
}

async fn choose(world: &World, names: &Names, choice: Choice) {
    *world.choice.lock().unwrap() = Some(choice);
    names.choose(Source::Window).await.unwrap();
    settle().await;
}

const AUTOMATIC: Choice = Choice::Window {
    id: 0,
    marks: false,
};
const MARKED: Choice = Choice::Window { id: 0, marks: true };

/// The page of a tab, with its turn to send.
struct Page {
    host: String,
    path: String,
    lease: String,
    /// Kept open: the turn is of the page that listens.
    _events: TcpStream,
}

const PICTURE: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x04\0\0\0\x04";

/// The host and the path of the page at `url`.
fn parts(url: &str) -> (&str, &str) {
    let address = url.strip_prefix("http://").unwrap();
    address.split_once('/').unwrap()
}

impl Page {
    async fn open(url: &str) -> Self {
        let (host, path) = parts(url);
        let mut events = TcpStream::connect(host).await.unwrap();
        let asked = format!("GET /{path}events HTTP/1.1\r\nHost: {host}\r\n\r\n");
        events.write_all(asked.as_bytes()).await.unwrap();
        let mut heard = vec![0; 4096];
        let length = events.read(&mut heard).await.unwrap();
        let heard = String::from_utf8_lossy(&heard[..length]).into_owned();
        let lease = heard.split("data: ").nth(1).unwrap();
        Self {
            host: host.to_owned(),
            path: path.to_owned(),
            lease: lease.split('\n').next().unwrap().to_owned(),
            _events: events,
        }
    }

    /// Sends a picture and gives the status line.
    async fn send(&self, at: i64, picture: &[u8]) -> String {
        let (host, path, lease) = (&self.host, &self.path, &self.lease);
        let mut post = TcpStream::connect(host).await.unwrap();
        let head = format!(
            "POST /{path}frame?at={at}&tile=0 HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nX-Hub-Session: {lease}\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\r\n",
            picture.len()
        );
        post.write_all(head.as_bytes()).await.unwrap();
        post.write_all(picture).await.unwrap();
        let mut answer = vec![0; 4096];
        let length = post.read(&mut answer).await.unwrap();
        let answer = String::from_utf8_lossy(&answer[..length]).into_owned();
        answer.lines().next().unwrap().to_owned()
    }
}

async fn open_tab(world: &World, names: &Names) -> String {
    names.choose(Source::Tab).await.unwrap();
    world.opened.lock().unwrap().last().unwrap().clone()
}

async fn is_gone(url: &str) {
    let address = parts(url).0;
    let gone = async {
        while TcpStream::connect(address).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), gone)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_names_of_a_chosen_window_are_told() {
    let (world, names) = world();
    names.level(0.003);
    assert_eq!(world.told(), Vec::<String>::new());
    talk(&world, &names, 1_000).await;
    talk(&world, &names, 3_000).await;
    // It is offered once, and nothing is taken before a window is chosen.
    assert_eq!(world.told(), ["readable"]);
    assert_eq!(world.reads(), []);

    choose(&world, &names, AUTOMATIC).await;
    assert_eq!(*world.offered.lock().unwrap(), ["Zoom Meeting", "Notas"]);
    talk(&world, &names, 10_000).await;
    assert_eq!(world.reads(), [(100, false)]);
    assert_eq!(world.told(), ["10000 Ana"]);
    // The same picture is not read again.
    talk(&world, &names, 11_000).await;
    assert_eq!(world.reads(), []);

    // While one is being read the next one is dropped.
    world.slow.store(true, Ordering::SeqCst);
    *world.shade.lock().unwrap() = Some(40);
    talk(&world, &names, 12_000).await;
    *world.shade.lock().unwrap() = Some(80);
    talk(&world, &names, 13_000).await;
    assert_eq!(world.reads(), [(100, false)]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(world.told(), ["12000 Ana"]);
    // The one that was not taken while another was read is read afterwards.
    talk(&world, &names, 13_900).await;
    assert_eq!(world.reads(), [(100, false)]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(world.told(), ["13900 Ana"]);

    // What was being read of a source that was left is not told.
    *world.shade.lock().unwrap() = Some(120);
    talk(&world, &names, 15_000).await;
    assert_eq!(world.reads(), [(100, false)]);
    // Nothing of another source is read while the one that was left is still being read.
    choose(&world, &names, AUTOMATIC).await;
    talk(&world, &names, 16_000).await;
    assert_eq!(world.reads(), []);
    choose(&world, &names, Choice::Without).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(world.told(), Vec::<String>::new());
    world.reads();
    talk(&world, &names, 20_000).await;
    assert_eq!(world.reads(), []);
}

#[tokio::test]
async fn a_window_that_cannot_be_read_is_told_once() {
    let (world, names) = world();
    choose(&world, &names, AUTOMATIC).await;
    *world.answer.lock().unwrap() = Some(Err(Unreadable));
    talk(&world, &names, 10_000).await;
    *world.shade.lock().unwrap() = Some(20);
    talk(&world, &names, 11_000).await;
    assert_eq!(world.told(), ["unreadable"]);
    assert_eq!(world.reads(), [(100, false)]);

    // Another source begins anew; a window that is gone is not taken again.
    *world.answer.lock().unwrap() = Some(Ok(Some("Ana")));
    choose(&world, &names, AUTOMATIC).await;
    *world.shade.lock().unwrap() = None;
    talk(&world, &names, 20_000).await;
    *world.shade.lock().unwrap() = Some(50);
    world.pictures.store(0, Ordering::SeqCst);
    talk(&world, &names, 21_000).await;
    assert_eq!(world.pictures.load(Ordering::SeqCst), 0);
    assert_eq!(world.told(), ["unreadable"]);
    assert_eq!(world.reads(), []);

    world.titles.lock().unwrap().clear();
    assert!(names.choose(Source::Window).await.is_err());
}

#[tokio::test]
async fn the_marked_part_is_what_is_read() {
    let (world, names) = world();
    let region = Region {
        x: 0.0,
        y: 0.0,
        width: 0.2,
        height: 0.2,
    };
    *world.region.lock().unwrap() = Some(region);
    choose(&world, &names, MARKED).await;
    talk(&world, &names, 10_000).await;
    assert_eq!(world.reads(), [(40, true)]);

    // Who gives up on marking reads nothing.
    *world.region.lock().unwrap() = None;
    choose(&world, &names, MARKED).await;
    talk(&world, &names, 30_000).await;
    assert_eq!(world.reads(), []);
}

#[tokio::test]
async fn the_tab_takes_the_place_of_the_window_until_the_end() {
    let (world, names) = world();
    choose(&world, &names, AUTOMATIC).await;
    names.choose(Source::Tab).await.unwrap();
    let url = world.opened.lock().unwrap()[0].clone();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    // The page of the tab is told how loud the others are.
    let (host, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let mut page = TcpStream::connect(host).await.unwrap();
    let asked = format!("GET /{path}events HTTP/1.1\r\nHost: {host}\r\n\r\n");
    page.write_all(asked.as_bytes()).await.unwrap();
    settle().await;
    talk(&world, &names, 10_000).await;
    assert_eq!(world.reads(), []);
    let mut heard = vec![0; 4096];
    let length = page.read(&mut heard).await.unwrap();
    let heard = String::from_utf8_lossy(&heard[..length]).into_owned();
    assert!(heard.contains("data: 1 10000"), "{heard}");

    // A picture of the tab is not turned down while the window that was left is still being read.
    world.slow.store(true, Ordering::SeqCst);
    choose(&world, &names, AUTOMATIC).await;
    *world.shade.lock().unwrap() = Some(40);
    talk(&world, &names, 11_000).await;
    names.choose(Source::Tab).await.unwrap();
    let url = world.opened.lock().unwrap()[1].clone();
    let page = Page::open(&url).await;
    assert_eq!(page.send(11_000, PICTURE).await, "HTTP/1.1 204 No Content");
    tokio::time::sleep(Duration::from_millis(400)).await;
    world.reads();

    names.close().await;
    assert!(world.closed.load(Ordering::SeqCst));
    is_gone(&url).await;
    choose(&world, &names, AUTOMATIC).await;
    talk(&world, &names, 20_000).await;
    assert_eq!(world.reads(), []);
    // Nor a tab is opened or anything offered once the recording ended.
    names.choose(Source::Tab).await.unwrap();
    assert_eq!(world.opened.lock().unwrap().len(), 2);
    world.told();
    talk(&world, &names, 30_000).await;
    assert_eq!(world.told(), Vec::<String>::new());
}

#[tokio::test]
async fn what_the_tab_sends_is_read_one_at_a_time_until_it_cannot_be() {
    let (world, names) = world();
    let first = open_tab(&world, &names).await;
    let url = open_tab(&world, &names).await;
    // The address of each tab cannot be guessed from another.
    assert_ne!(parts(&first).1, parts(&url).1);
    let page = Page::open(&url).await;
    for wrong in [
        &b"\x89PNG\r\n\x1a\n\0\0\0\rIDAT\0\0\0\x04\0\0\0\x04"[..],
        &b"GIF89a\0\0\0\0\0\rIHDR\0\0\0\x04\0\0\0\x04"[..],
    ] {
        assert_eq!(page.send(0, wrong).await, "HTTP/1.1 400 Bad Request");
    }
    world.slow.store(true, Ordering::SeqCst);
    tokio::join!(page.send(0, PICTURE), page.send(0, PICTURE));
    assert_eq!(world.reads().len(), 1);
    world.slow.store(false, Ordering::SeqCst);

    *world.answer.lock().unwrap() = Some(Err(Unreadable));
    let refused = "HTTP/1.1 503 Service Unavailable";
    assert_eq!(page.send(0, PICTURE).await, refused);
    *world.answer.lock().unwrap() = Some(Ok(Some("Ana")));
    world.told();
    world.reads();
    assert_eq!(page.send(0, PICTURE).await, refused);
    assert_eq!((world.told().len(), world.reads().len()), (0, 0));
}

#[tokio::test]
async fn a_source_that_was_left_takes_nothing_of_the_next_one() {
    let (world, names) = world();
    // Who goes without a window before anybody talked is still offered to choose one.
    choose(&world, &names, Choice::Without).await;
    talk(&world, &names, 1_000).await;
    assert_eq!(world.told(), ["readable"]);

    // Closing the question without an answer keeps the window that was chosen.
    choose(&world, &names, AUTOMATIC).await;
    choose(&world, &names, Choice::Nothing).await;
    talk(&world, &names, 10_000).await;
    assert_eq!(world.reads().len(), 1);
    world.told();

    // What fails of a window that was left is not told.
    *world.answer.lock().unwrap() = Some(Err(Unreadable));
    world.slow.store(true, Ordering::SeqCst);
    *world.shade.lock().unwrap() = Some(40);
    talk(&world, &names, 20_000).await;
    choose(&world, &names, Choice::Without).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(world.told(), Vec::<String>::new());

    // A tab that the system does not open does not stay.
    world.refuses.store(true, Ordering::SeqCst);
    assert!(names.choose(Source::Tab).await.is_err());
    let url = world.opened.lock().unwrap().last().unwrap().clone();
    is_gone(&url).await;
}

#[tokio::test]
async fn what_is_asked_of_the_person_ends_with_the_recording() {
    let (world, names) = world();
    world.waits.store(true, Ordering::SeqCst);
    names.choose(Source::Window).await.unwrap();
    settle().await;
    assert!(!world.left.load(Ordering::SeqCst));
    names.close().await;
    settle().await;
    assert!(world.left.load(Ordering::SeqCst));
}

#[test]
fn a_drag_marks_a_part_of_the_picture() {
    let marked = |from, to| Region::dragged(from, to, 1_000, 500).map(|it| (it.x, it.y, it.width));
    assert_eq!(marked((0.5, 0.4), (0.25, 0.2)), Some((0.25, 0.2, 0.25)));
    assert_eq!(marked((-1.0, -1.0), (0.5, 0.25)), Some((0.0, 0.0, 0.5)));
    // Narrower than 16 points, lower than 8 and taller than 0.35 of the picture.
    assert_eq!(marked((0.0, 0.0), (0.015, 0.1)), None);
    assert_eq!(marked((0.0, 0.0), (0.1, 0.015)), None);
    assert_eq!(marked((0.0, 0.0), (0.1, 0.36)), None);
    assert!(marked((0.0, 0.0), (0.016, 0.016)).is_some());
    assert!(marked((0.0, 0.0), (0.1, 0.35)).is_some());
}
