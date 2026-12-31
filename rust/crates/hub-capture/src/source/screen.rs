//! What the computer plays, from macOS 13 to 14.1: only the sound of a capture of the screen, whose
//! permission it needs.

use std::ptr::NonNull;
use std::sync::mpsc::{Sender, channel};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass as _, define_class, msg_send};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType,
};

use crate::track::{Line, Source};
use crate::webm::RATE;

define_class!(
    // SAFETY: the superclass has no rules for those that inherit it, and there is no `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = Line]
    struct Heard;

    unsafe impl NSObjectProtocol for Heard {}

    unsafe impl SCStreamOutput for Heard {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _: &SCStream, buffer: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Audio
                && let Some(samples) = samples(buffer)
            {
                self.ivars().hear(samples);
            }
        }
    }

    unsafe impl SCStreamDelegate for Heard {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _: &SCStream, error: &NSError) {
            self.ivars()
                .broken(error.localizedDescription().to_string());
        }
    }
);

/// One channel of `f32`, as the capture is configured.
fn samples(buffer: &CMSampleBuffer) -> Option<Vec<f32>> {
    // SAFETY: the buffer lives until the call of the system ends.
    let data = unsafe { buffer.data_buffer() }?;
    // SAFETY: as above.
    let size = unsafe { data.data_length() };
    let mut samples = vec![0_f32; size / size_of::<f32>()];
    let into = NonNull::new(samples.as_mut_ptr())?.cast();
    // SAFETY: `into` has room for what is asked, that is not more than what there is.
    let status = unsafe { data.copy_data_bytes(0, samples.len() * size_of::<f32>(), into) };
    (status == 0).then_some(samples)
}

struct Playing {
    stream: Retained<SCStream>,
    _heard: Retained<Heard>,
}

impl Source for Playing {
    fn rate(&self) -> Option<u32> {
        Some(RATE)
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        // SAFETY: a capture that already stopped only answers with an error.
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

fn why(error: *mut NSError) -> Result<(), String> {
    // SAFETY: it is null or an error that lives until the call of the system ends.
    match unsafe { error.as_ref() } {
        Some(error) => Err(error.localizedDescription().to_string()),
        None => Ok(()),
    }
}

fn filter(content: &SCShareableContent) -> Option<Retained<SCContentFilter>> {
    // SAFETY: the initializer of the class, over an object just allocated.
    unsafe {
        let display = content.displays().firstObject()?;
        Some(SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            &display,
            &NSArray::new(),
        ))
    }
}

/// The filter goes from the thread of the system to the one that waits for it.
struct Sent(Retained<SCContentFilter>);

// SAFETY: nobody else has it, and it does not change once it is made.
unsafe impl Send for Sent {}

fn ask(tell: Sender<Result<Sent, String>>) {
    let listed = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: it is null or lives until the call of the system ends.
            let content = unsafe { content.as_ref() };
            let filter = why(error).and_then(|()| {
                let filter = content.and_then(filter);
                filter
                    .map(Sent)
                    .ok_or_else(|| "there is no screen".to_owned())
            });
            let _ = tell.send(filter);
        },
    );
    // SAFETY: the system keeps the block until it calls it.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&listed) };
}

pub fn open(line: Line) -> Result<Box<dyn Source>, String> {
    let gone = |_| "the system did not answer".to_owned();
    let (tell, listed) = channel();
    ask(tell);
    let Sent(filter) = listed.recv().map_err(gone)??;
    let heard = Heard::alloc().set_ivars(line);
    // SAFETY: the initializer of `NSObject`, over an object just allocated.
    let heard: Retained<Heard> = unsafe { msg_send![super(heard), init] };
    // SAFETY: the calls of the documentation, with objects that live as long as `Playing`.
    let stream = unsafe {
        let configuration = SCStreamConfiguration::new();
        configuration.setCapturesAudio(true);
        configuration.setSampleRate(RATE.cast_signed() as isize);
        configuration.setChannelCount(1);
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &configuration,
            Some(ProtocolObject::from_ref(&*heard)),
        );
        let added = stream.addStreamOutput_type_sampleHandlerQueue_error(
            ProtocolObject::from_ref(&*heard),
            SCStreamOutputType::Audio,
            None,
        );
        added.map_err(|error| error.localizedDescription().to_string())?;
        stream
    };
    let (tell, started) = channel();
    let told = RcBlock::new(move |error: *mut NSError| {
        let _ = tell.send(why(error));
    });
    // SAFETY: the system keeps the block until it calls it.
    unsafe { stream.startCaptureWithCompletionHandler(Some(&told)) };
    started.recv().map_err(gone)??;
    Ok(Box::new(Playing {
        stream,
        _heard: heard,
    }))
}
