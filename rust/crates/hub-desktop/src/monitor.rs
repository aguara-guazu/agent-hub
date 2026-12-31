//! `linux-monitor.ts`: records what the computer plays on Linux, without opening the microphone. With
//! PulseAudio or, without it, with PipeWire.

use std::path::PathBuf;
use std::process::Stdio;

use tokio::io::AsyncReadExt as _;
use tokio::task::JoinHandle;

/// Mono, 16 bits, 16 kHz.
const PULSE: [&str; 6] = [
    "--device=@DEFAULT_MONITOR@",
    "--raw",
    "--format=s16le",
    "--rate=16000",
    "--channels=1",
    "--latency-msec=80",
];
const PIPEWIRE: [&str; 6] = [
    "-P",
    "{ stream.capture.sink = true }",
    "--rate=16000",
    "--channels=1",
    "--format=s16",
    "-",
];

/// Records until it is dropped.
pub struct Monitor(JoinHandle<()>);

impl Drop for Monitor {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct Programs {
    pub parec: PathBuf,
    pub pw_record: PathBuf,
}

impl Default for Programs {
    fn default() -> Self {
        Self {
            parec: "parec".into(),
            pw_record: "pw-record".into(),
        }
    }
}

/// `lost` is told once, when no program records or the one that did ends.
pub fn open(
    programs: Programs,
    mut heard: impl FnMut(&[u8]) + Send + 'static,
    lost: impl FnOnce() + Send + 'static,
) -> Monitor {
    Monitor(tokio::spawn(async move {
        for (program, args) in [(programs.parec, PULSE), (programs.pw_record, PIPEWIRE)] {
            // The other program is not tried after this one records: the cut would not be seen.
            if record(program, args, &mut heard).await {
                break;
            }
        }
        lost();
    }))
}

/// `true` when it recorded something before it ended.
async fn record(program: PathBuf, args: [&str; 6], heard: &mut impl FnMut(&[u8])) -> bool {
    let mut program = tokio::process::Command::new(program);
    crate::appimage::clean(program.as_std_mut());
    let child = program
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let Ok(mut child) = child else { return false };
    let Some(mut output) = child.stdout.take() else {
        return false;
    };
    let (mut recorded, mut bytes) = (false, vec![0; 64 * 1024]);
    while let Ok(size @ 1..) = output.read(&mut bytes).await {
        recorded = true;
        heard(&bytes[..size]);
    }
    // It may close its output and go on.
    let _ = child.wait().await;
    recorded
}
