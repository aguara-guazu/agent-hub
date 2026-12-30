//! Paths spelled as Node's `path.join` spells them. The manifest and the reports keep them as
//! text, so a separator of another system would make a file of the hub unknown to it.

use std::path::{Path, PathBuf};

pub(crate) trait Under {
    /// Joins a relative path written with `/`, one component at a time.
    fn under(&self, relative: &str) -> PathBuf;
}

impl Under for Path {
    fn under(&self, relative: &str) -> PathBuf {
        relative
            .split('/')
            .fold(self.to_path_buf(), |path, part| path.join(part))
    }
}
