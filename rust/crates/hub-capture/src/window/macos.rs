//! The windows of macOS, with `ScreenCaptureKit`: a screenshot from macOS 14, and the first picture of
//! a capture on macOS 13. Both need the permission of the capture of the screen.

use std::ffi::c_void;
use std::sync::mpsc::SyncSender;
use std::sync::mpsc::{Sender, channel, sync_channel};
use std::time::Duration;

use block2::RcBlock;
use hub_desktop::modules::transcriptions::speakers::screens::{
    LONGEST_SIDE, Window, fitted, from_bgrx,
};
use hub_desktop::modules::transcriptions::speakers::view::Frame;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, ProtocolObject};
use objc2::{AnyThread, DefinedClass as _, define_class, msg_send};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
};
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};

const PATIENCE: Duration = Duration::from_secs(5);
/// The points of a window are this many pixels on macOS 13, which does not tell it.
const SCALE_WITHOUT_TELLING: f64 = 2.0;

/// What goes from the thread of the system to the one that waits for it.
struct Passed<T>(T);

// SAFETY: nobody else has it once it is sent, and it does not change.
unsafe impl<T> Send for Passed<T> {}

fn content() -> Option<Retained<SCShareableContent>> {
    let (tell, listed) = channel();
    let told = RcBlock::new(move |content: *mut SCShareableContent, _: *mut NSError| {
        // SAFETY: it is null or an object that is kept from here on.
        let content = unsafe { Retained::retain(content) };
        let _ = tell.send(content.map(Passed));
    });
    // SAFETY: the system keeps the block until it calls it.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &told,
        );
    }
    let Passed(content) = listed.recv_timeout(PATIENCE).ok()??;
    Some(content)
}

/// The windows of the other programs, in the layer of the usual ones.
fn others(content: &SCShareableContent) -> Vec<(Retained<SCWindow>, String)> {
    let own = std::process::id().cast_signed();
    // SAFETY: getters of objects that the content holds.
    let windows = unsafe { content.windows() };
    let of_another = |window: Retained<SCWindow>| {
        // SAFETY: as above.
        unsafe {
            let owner = window.owningApplication()?.processID();
            let title = window.title()?.to_string();
            let title = title.trim().to_owned();
            let usual = window.windowLayer() == 0 && owner != own && !title.is_empty();
            usual.then_some((window, title))
        }
    };
    windows
        .to_vec()
        .into_iter()
        .filter_map(of_another)
        .collect()
}

pub fn windows() -> Option<Vec<Window>> {
    let content = content()?;
    let windows = others(&content).into_iter();
    let windows = windows.map(|(window, title)| Window {
        // SAFETY: a getter of the window.
        id: u64::from(unsafe { window.windowID() }),
        title,
    });
    Some(windows.collect())
}

/// The image as red, green, blue and opacity.
fn drawn(image: &CGImage) -> Option<Frame> {
    let (width, height) = (CGImage::width(Some(image)), CGImage::height(Some(image)));
    if width == 0 || height == 0 {
        return None;
    }
    let mut points = vec![0_u8; 4 * width * height];
    let colors = CGColorSpace::new_device_rgb()?;
    let into: *mut c_void = points.as_mut_ptr().cast();
    // SAFETY: `points` has the rows of 8 bits for each band that are told, and it lives as long
    // as the context.
    let context = unsafe {
        CGBitmapContextCreate(
            into,
            width,
            height,
            8,
            4 * width,
            Some(&colors),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }?;
    let size = CGSize {
        width: width as f64,
        height: height as f64,
    };
    let whole = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size,
    };
    CGContext::draw_image(Some(&context), whole, Some(image));
    drop(context);
    Some(Frame {
        points,
        width,
        height,
    })
}

fn screenshot(filter: &SCContentFilter, configuration: &SCStreamConfiguration) -> Option<Frame> {
    let (tell, taken) = channel();
    let told = RcBlock::new(move |image: *mut CGImage, _: *mut NSError| {
        // SAFETY: it is null or lives until the call of the system ends.
        let _ = tell.send(unsafe { image.as_ref() }.and_then(drawn));
    });
    // SAFETY: the system keeps the block until it calls it.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            filter,
            configuration,
            Some(&told),
        );
    }
    taken.recv_timeout(PATIENCE).ok()?
}

/// The points of a picture of a capture, when it carries one.
fn pictured(buffer: &CMSampleBuffer) -> Option<Frame> {
    // SAFETY: the buffer lives until the call of the system ends.
    let image = unsafe { buffer.image_buffer() }?;
    let locked = CVPixelBufferLockFlags::ReadOnly;
    // SAFETY: it is unlocked below, after the last use of its address.
    if unsafe { CVPixelBufferLockBaseAddress(&image, locked) } != 0 {
        return None;
    }
    let (width, height) = (
        CVPixelBufferGetWidth(&image),
        CVPixelBufferGetHeight(&image),
    );
    let stride = CVPixelBufferGetBytesPerRow(&image);
    let start = CVPixelBufferGetBaseAddress(&image).cast::<u8>();
    let frame = (!start.is_null())
        .then(|| {
            // SAFETY: while locked there are `height` rows of `stride` bytes from the address.
            let data = unsafe { std::slice::from_raw_parts(start, stride * height) };
            from_bgrx(data, width, height, stride)
        })
        .flatten();
    // SAFETY: it was locked with the same flags.
    unsafe { CVPixelBufferUnlockBaseAddress(&image, locked) };
    frame
}

define_class!(
    // SAFETY: the superclass has no rules for those that inherit it, and there is no `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = SyncSender<Frame>]
    struct First;

    unsafe impl NSObjectProtocol for First {}

    unsafe impl SCStreamOutput for First {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _: &SCStream, buffer: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen
                && let Some(frame) = pictured(buffer)
            {
                // Only the first one is waited for.
                let _ = self.ivars().try_send(frame);
            }
        }
    }
);

fn started(tell: Sender<bool>) -> RcBlock<dyn Fn(*mut NSError)> {
    RcBlock::new(move |error: *mut NSError| {
        let _ = tell.send(error.is_null());
    })
}

fn captured(filter: &SCContentFilter, configuration: &SCStreamConfiguration) -> Option<Frame> {
    let (tell, taken) = sync_channel(1);
    let first = First::alloc().set_ivars(tell);
    // SAFETY: the initializer of `NSObject`, over an object just allocated.
    let first: Retained<First> = unsafe { msg_send![super(first), init] };
    // SAFETY: the calls of the documentation, with objects that live until the capture stops.
    let stream = unsafe {
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            filter,
            configuration,
            None,
        );
        let added = stream.addStreamOutput_type_sampleHandlerQueue_error(
            ProtocolObject::from_ref(&*first),
            SCStreamOutputType::Screen,
            None,
        );
        added.ok()?;
        stream
    };
    let (tell, ran) = channel();
    let told = started(tell);
    // SAFETY: the system keeps the block until it calls it.
    unsafe { stream.startCaptureWithCompletionHandler(Some(&told)) };
    let frame = match ran.recv_timeout(PATIENCE) {
        Ok(true) => taken.recv_timeout(PATIENCE).ok(),
        _ => None,
    };
    // SAFETY: a capture that did not start only answers with an error.
    unsafe { stream.stopCaptureWithCompletionHandler(None) };
    frame
}

pub fn picture(id: u64) -> Option<Frame> {
    let content = content()?;
    let (window, _) = others(&content).into_iter().find(|(window, _)| {
        // SAFETY: a getter of the window.
        u64::from(unsafe { window.windowID() }) == id
    })?;
    let has_screenshots = AnyClass::get(c"SCScreenshotManager").is_some();
    // SAFETY: the initializers and setters of the documentation; `pointPixelScale` is asked only
    // where screenshots are, which is from the same macOS.
    let (filter, configuration) = unsafe {
        let filter =
            SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window);
        let scale = match has_screenshots {
            true => f64::from(filter.pointPixelScale()),
            false => SCALE_WITHOUT_TELLING,
        };
        let size = window.frame().size;
        let pixels = |points: f64| (points * scale).round().clamp(1.0, 16_384.0) as usize;
        let (mut width, mut height) = (pixels(size.width), pixels(size.height));
        if width.max(height) > LONGEST_SIDE {
            (width, height) = fitted(width, height);
        }
        let configuration = SCStreamConfiguration::new();
        configuration.setWidth(width);
        configuration.setHeight(height);
        configuration.setShowsCursor(false);
        configuration.setPixelFormat(kCVPixelFormatType_32BGRA);
        (filter, configuration)
    };
    match has_screenshots {
        true => screenshot(&filter, &configuration),
        false => captured(&filter, &configuration),
    }
}
