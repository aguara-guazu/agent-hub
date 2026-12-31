//! A job of Windows: what is in it, and all that they start, ends with it.

use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;

use tokio::process::Child;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

/// For a program that has not to run until the job has it.
pub const SUSPENDED: u32 = 0x4;

/// Who makes it has the only handle, which no program inherits: when it is gone, so is the job.
pub struct Job(OwnedHandle);

fn length<T>() -> u32 {
    u32::try_from(size_of::<T>()).unwrap_or(u32::MAX)
}

#[allow(unsafe_code)]
impl Job {
    pub fn new() -> io::Result<Self> {
        // SAFETY: a null name and null attributes ask for an unnamed job that is not inherited.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle has just been created and nothing else owns it.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(job) });
        // SAFETY: a structure of integers, for which zero is a valid value.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the pointer and the length are those of a structure of the class that is asked.
        let set = unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                length::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(),
            )
        };
        match set {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(job),
        }
    }

    /// Takes a process that was started [`SUSPENDED`] and lets it begin.
    pub fn take(&self, program: &Child) -> io::Result<()> {
        let (Some(process), Some(id)) = (program.raw_handle(), program.id()) else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        // SAFETY: both handles are open during the call.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        resume(id)
    }

    /// Whether the order was given. It reaches those that a program that is gone left too.
    pub fn end(&self) -> bool {
        // SAFETY: the handle is open while `self` is.
        unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) != 0 }
    }
}

/// A process that has not begun has a single thread.
#[allow(unsafe_code)]
fn resume(process: u32) -> io::Result<()> {
    // SAFETY: it takes two integers, and the result is checked.
    let threads = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if threads == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle has just been created and nothing else owns it.
    let threads = unsafe { OwnedHandle::from_raw_handle(threads) };
    // SAFETY: a structure of integers, for which zero is a valid value.
    let mut thread: THREADENTRY32 = unsafe { zeroed() };
    thread.dwSize = length::<THREADENTRY32>();
    // SAFETY: the snapshot is open and the structure says its own size.
    let mut found = unsafe { Thread32First(threads.as_raw_handle(), &raw mut thread) };
    while found != 0 {
        if thread.th32OwnerProcessID == process {
            // SAFETY: it takes three integers, and the result is checked.
            let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread.th32ThreadID) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the handle has just been created and nothing else owns it.
            let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
            // SAFETY: the handle is open and can resume the thread.
            return match unsafe { ResumeThread(handle.as_raw_handle()) } {
                u32::MAX => Err(io::Error::last_os_error()),
                _ => Ok(()),
            };
        }
        // SAFETY: as for the first one.
        found = unsafe { Thread32Next(threads.as_raw_handle(), &raw mut thread) };
    }
    Err(io::Error::from(io::ErrorKind::NotFound))
}
