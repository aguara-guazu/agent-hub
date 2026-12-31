//! The libraries that come with the hub.

use std::path::Path;

use ort::environment::Environment;
use ort::session::Session;
use ort::session::builder::{AutoDevicePolicy, GraphOptimizationLevel};

use crate::Failure;

#[cfg(target_os = "macos")]
const ONNX: &str = "libonnxruntime.1.30.0.dylib";
#[cfg(target_os = "linux")]
const ONNX: &str = "libonnxruntime.so.1";
#[cfg(windows)]
const ONNX: &str = "onnxruntime.dll";

pub fn told(error: impl std::fmt::Display) -> Failure {
    error.to_string()
}

#[cfg(target_os = "macos")]
pub const VIPS: &str = "libvips-cpp.8.18.7.dylib";
#[cfg(target_os = "linux")]
pub const VIPS: &str = "libvips-cpp.so.8.18.7";
#[cfg(windows)]
pub const VIPS: &str = "libvips-42.dll";

pub fn onnx(libraries: &Path) -> Result<Environment, Failure> {
    let library = ort::init_from(libraries.join(ONNX)).map_err(told)?;
    library.build().map_err(told)
}

/// One thread, so that the computer stays free, and without the arena of the CPU: it grows in
/// blocks of twice the size, up to several times what a long text needs.
pub fn session(environment: &Environment, path: &Path) -> Result<Session, Failure> {
    let open = || {
        Session::builder(environment)?
            // By itself it would choose CoreML on a Mac, whose results differ.
            .with_auto_device(AutoDevicePolicy::PreferCPU)?
            .with_optimization_level(GraphOptimizationLevel::All)?
            .with_intra_threads(1)?
            .with_inter_threads(1)?
            .with_execution_providers([ort::ep::CPU::default()
                .with_arena_allocator(false)
                .build()])?
            .commit_from_file(path)
    };
    open().map_err(told)
}
