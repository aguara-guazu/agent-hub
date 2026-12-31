//! The windows of X11, read from the pixmap behind each one. Wayland does not give them.

use hub_desktop::modules::transcriptions::speakers::screens::{Window, from_bgrx};
use hub_desktop::modules::transcriptions::speakers::view::Frame;
use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, ImageFormat, ImageOrder, Window as Id,
};
use x11rb::rust_connection::RustConnection;

/// The sides and the points of what is read at most.
const LONGEST_READ: usize = 8192;
const MOST_POINTS: usize = 18_000_000;
const MOST_WINDOWS: u32 = 256;

fn connected() -> Option<(RustConnection, Id)> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let wayland = set("WAYLAND_DISPLAY")
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind == "wayland");
    if !set("DISPLAY") || wayland {
        return None;
    }
    let (connection, screen) = x11rb::connect(None).ok()?;
    let root = connection.setup().roots.get(screen)?.root;
    Some((connection, root))
}

fn atom(connection: &RustConnection, name: &str) -> Option<u32> {
    let atom = connection.intern_atom(false, name.as_bytes()).ok()?;
    Some(atom.reply().ok()?.atom)
}

fn property(connection: &RustConnection, window: Id, name: u32, length: u32) -> Option<Vec<u8>> {
    let asked = connection.get_property(false, window, name, AtomEnum::ANY, 0, length);
    let reply = asked.ok()?.reply().ok()?;
    (!reply.value.is_empty()).then_some(reply.value)
}

fn numbers(data: &[u8]) -> impl Iterator<Item = u32> + '_ {
    let (values, _) = data.as_chunks::<4>();
    values.iter().map(|value| u32::from_ne_bytes(*value))
}

pub fn windows() -> Option<Vec<Window>> {
    let (connection, root) = connected()?;
    let list = atom(&connection, "_NET_CLIENT_LIST")?;
    let title = atom(&connection, "_NET_WM_NAME")?;
    let process = atom(&connection, "_NET_WM_PID")?;
    let mut found = Vec::new();
    for id in numbers(&property(&connection, root, list, MOST_WINDOWS)?) {
        let owner = property(&connection, id, process, 1);
        if owner.and_then(|data| numbers(&data).next()) == Some(std::process::id()) {
            continue;
        }
        let name = property(&connection, id, title, 512)
            .or_else(|| property(&connection, id, AtomEnum::WM_NAME.into(), 512));
        let Some(name) = name else { continue };
        let name = String::from_utf8_lossy(&name);
        let name = name.split('\0').next().unwrap_or_default().trim();
        if !name.is_empty() {
            found.push(Window {
                id: id.into(),
                title: name.to_owned(),
            });
        }
    }
    Some(found)
}

pub fn picture(id: u64) -> Option<Frame> {
    let window = Id::try_from(id).ok()?;
    let (connection, _) = connected()?;
    connection
        .composite_query_version(0, 4)
        .ok()?
        .reply()
        .ok()?;
    let redirected = connection.composite_redirect_window(window, Redirect::AUTOMATIC);
    redirected.ok()?.check().ok()?;
    let pixmap = connection.generate_id().ok()?;
    let named = connection.composite_name_window_pixmap(window, pixmap);
    named.ok()?.check().ok()?;
    let geometry = connection.get_geometry(pixmap).ok()?.reply().ok()?;
    let (width, height) = (usize::from(geometry.width), usize::from(geometry.height));
    let fits = (1..=LONGEST_READ).contains(&width)
        && (1..=LONGEST_READ).contains(&height)
        && width * height <= MOST_POINTS;
    let setup = connection.setup();
    let layout = setup
        .pixmap_formats
        .iter()
        .find(|format| format.depth == geometry.depth);
    let is_bgrx = setup.image_byte_order == ImageOrder::LSB_FIRST
        && matches!(geometry.depth, 24 | 32)
        && layout.is_some_and(|format| format.bits_per_pixel == 32);
    let frame = (fits && is_bgrx)
        .then(|| {
            let image = connection.get_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                0,
                0,
                geometry.width,
                geometry.height,
                u32::MAX,
            );
            let image = image.ok()?.reply().ok()?;
            from_bgrx(&image.data, width, height, width * 4)
        })
        .flatten();
    let _ = connection.free_pixmap(pixmap);
    let _ = connection.flush();
    frame
}
