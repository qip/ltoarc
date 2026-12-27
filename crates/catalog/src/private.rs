//! Files that say what is saved, or hold some of it, are made for their owner alone. What
//! exists already keeps its permissions: someone may have opened it to others on purpose.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

/// Directory `p` and those it is in, as far as they are missing.
pub fn dir(p: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(p)
}

/// An empty file `p` to write, in place of what it held.
pub fn file(p: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(p)
}

/// An empty file `p`, unless there is one.
pub fn touch(p: &Path) -> io::Result<()> {
    match OpenOptions::new().write(true).create_new(true).mode(0o600).open(p) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}
