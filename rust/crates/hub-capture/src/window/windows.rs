//! The windows of Windows, drawn by themselves into a picture, also while another one covers them.

use std::sync::LazyLock;
use std::time::Duration;

use hub_desktop::modules::transcriptions::speakers::screens::{Window, from_bgrx};
use hub_desktop::modules::transcriptions::speakers::view::Frame;
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits, GetWindowDC, ReleaseDC, SelectObject,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, WS_EX_TOOLWINDOW,
};

use super::once::Once;

/// `PrintWindow` waits for the program of the window, that may not answer.
const PATIENCE: Duration = Duration::from_secs(5);
static TAKING: LazyLock<Once> = LazyLock::new(Once::default);

/// Also what is drawn by the graphics card, as the one of a browser.
const WHOLE_CONTENT: u32 = 2;
const LONGEST_READ: i32 = 8192;

/// Kept from the screen by the system or its program, as one of another virtual desktop.
fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0_u32;
    // SAFETY: the buffer has the size that is told.
    let asked = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED.cast_unsigned(),
            (&raw mut cloaked).cast(),
            u32::try_from(size_of::<u32>()).unwrap_or_default(),
        )
    };
    asked >= 0 && cloaked != 0
}

unsafe extern "system" fn listed(window: HWND, into: LPARAM) -> i32 {
    // SAFETY: `into` is the list of `windows`, which lives while the system calls.
    let found = unsafe { &mut *(into as *mut Vec<Window>) };
    let mut title = [0_u16; 512];
    let mut process = 0;
    // SAFETY: the system gave the window, and the buffers have the sizes that are told.
    let length = unsafe {
        GetWindowThreadProcessId(window, &raw mut process);
        let tool = GetWindowLongW(window, GWL_EXSTYLE).cast_unsigned() & WS_EX_TOOLWINDOW != 0;
        let hidden = IsWindowVisible(window) == 0 || IsIconic(window) != 0;
        if hidden || tool || is_cloaked(window) {
            return 1;
        }
        GetWindowTextW(window, title.as_mut_ptr(), 512)
    };
    let length = usize::try_from(length).unwrap_or_default();
    let title = String::from_utf16_lossy(title.get(..length).unwrap_or_default());
    let title = title.trim();
    if process != std::process::id() && !title.is_empty() {
        found.push(Window {
            id: window as u64,
            title: title.to_owned(),
        });
    }
    1
}

pub fn windows() -> Option<Vec<Window>> {
    let mut found: Vec<Window> = Vec::new();
    // SAFETY: the callback takes the list that is passed, during this call only.
    let done = unsafe { EnumWindows(Some(listed), &raw mut found as LPARAM) };
    (done != 0).then_some(found)
}

pub fn picture(id: u64) -> Option<Frame> {
    TAKING.run(id, PATIENCE, move || drawn(id))
}

fn drawn(id: u64) -> Option<Frame> {
    let window = usize::try_from(id).ok()? as HWND;
    let mut area = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: a window that is gone only makes the calls answer with a failure.
    let known = unsafe { IsWindow(window) != 0 && GetWindowRect(window, &raw mut area) != 0 };
    let (width, height) = (area.right - area.left, area.bottom - area.top);
    if !known || !(1..=LONGEST_READ).contains(&width) || !(1..=LONGEST_READ).contains(&height) {
        return None;
    }
    let (wide, tall) = (usize::try_from(width).ok()?, usize::try_from(height).ok()?);
    let mut data = vec![0_u8; 4 * wide * tall];
    // SAFETY: every object made here is released here, and `data` has the size that the header
    // asks for: 32 bits for each point, so the rows have no padding.
    let drawn = unsafe {
        let screen = GetWindowDC(window);
        if screen.is_null() {
            return None;
        }
        let memory = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let mut drawn = false;
        if !memory.is_null() && !bitmap.is_null() {
            let before = SelectObject(memory, bitmap);
            let printed = PrintWindow(window, memory, WHOLE_CONTENT) != 0;
            SelectObject(memory, before);
            let mut header: BITMAPINFO = std::mem::zeroed();
            header.bmiHeader = BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or_default(),
                biWidth: width,
                // Negative for the rows from the top.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let rows = height.cast_unsigned();
            let into = data.as_mut_ptr().cast();
            let read = GetDIBits(
                memory,
                bitmap,
                0,
                rows,
                into,
                &raw mut header,
                DIB_RGB_COLORS,
            );
            drawn = printed && read == height;
        }
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        if !memory.is_null() {
            DeleteDC(memory);
        }
        ReleaseDC(window, screen);
        drawn
    };
    drawn
        .then(|| from_bgrx(&data, wide, tall, 4 * wide))
        .flatten()
}
