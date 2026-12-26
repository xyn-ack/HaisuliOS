// SPDX-License-Identifier: MIT

//! Paths.
//!
//! A path is normalised before use: components are separated by any number of `/`, `.` is dropped
//! and `..` goes up one level. There is no current directory: a path starts at the root, unless it
//! is relative to an open directory (`openat`).

use haisuli_rt::abi::errno::ENAMETOOLONG;
use haisuli_rt::abi::fcntl::PATH_MAX;

/// A normalised path: components joined by single `/`, without a leading or trailing one.
///
/// The root directory is the empty path.
#[derive(Clone, Copy)]
pub(crate) struct Path {
    bytes: [u8; PATH_MAX],
    len: usize,
}

impl Path {
    pub(crate) const ROOT: Path = Path {
        bytes: [0; PATH_MAX],
        len: 0,
    };

    /// Normalises `raw`, starting at directory `base` unless it is absolute.
    pub(crate) fn parse(base: &Path, raw: &[u8]) -> Result<Path, i64> {
        let mut path = if raw.starts_with(b"/") {
            Path::ROOT
        } else {
            *base
        };
        for component in raw.split(|&b| b == b'/') {
            match component {
                b"" | b"." => {}
                b".." => path.pop(),
                name => path.push(name)?,
            }
        }
        Ok(path)
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    pub(crate) fn is_root(&self) -> bool {
        self.len == 0
    }

    fn push(&mut self, name: &[u8]) -> Result<(), i64> {
        let separator = usize::from(!self.is_root());
        let end = self.len + separator + name.len();
        if end > PATH_MAX {
            return Err(-ENAMETOOLONG);
        }
        if separator == 1 {
            self.bytes[self.len] = b'/';
        }
        self.bytes[self.len + separator..end].copy_from_slice(name);
        self.len = end;
        Ok(())
    }

    fn pop(&mut self) {
        let slash = self.as_bytes().iter().rposition(|&b| b == b'/');
        self.len = slash.unwrap_or(0);
    }

    /// The directory that contains this path (the root for the root).
    pub(crate) fn parent(&self) -> Path {
        let mut parent = *self;
        parent.pop();
        parent
    }

    /// If this path lies below directory `dir`: the name of the entry of `dir` that it is in, and
    /// whether it is deeper down than that entry.
    pub(crate) fn child_of(&self, dir: &Path) -> Option<(&[u8], bool)> {
        let path = self.as_bytes();
        let rest = if dir.is_root() {
            path
        } else {
            path.strip_prefix(dir.as_bytes())?.strip_prefix(b"/")?
        };
        if rest.is_empty() {
            return None;
        }
        Some(match rest.iter().position(|&b| b == b'/') {
            Some(slash) => (&rest[..slash], true),
            None => (rest, false),
        })
    }
}
