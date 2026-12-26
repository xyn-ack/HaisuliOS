// SPDX-License-Identifier: MIT

//! Open files.
//!
//! Counts the references to the open file descriptions that file descriptors refer to.
//!
//! An *open file description* (POSIX) is what `open` creates: a file, an offset and an access
//! mode. All of that is in the file system server; the kernel knows a description by its *handle*,
//! a small number that it picks itself, and only counts who refers to it: the file descriptors of
//! tasks (see [`crate::task`]), of which `dup`, `dup2` and `task_fork` make several share one, and
//! the system calls that are using it. That is what makes `2>&1` work: both descriptors write at
//! the same offset. [`CONSOLE`] is the terminal, which is always there: reads and writes on it go
//! to the console server instead.
//!
//! The kernel picks the handle *before* it asks the server to open a file. So whatever becomes of
//! the thread that opens it, there is no open file that only the server knows of.
//!
//! When the last reference is gone, the server is to hear of it
//! ([`haisuli_abi::KMSG_FILES_CLOSED`]) before the handle is used again: until that is on its way,
//! the count stays at 0, which is not [`FREE`].

use core::sync::atomic::{AtomicU32, Ordering};
use haisuli_abi::vfs::MAX_OPEN;

/// The terminal's handle: every task starts with its standard input, output and error on it.
pub(crate) const CONSOLE: u8 = u8::MAX - 1;
const _: () = assert!(MAX_OPEN <= CONSOLE as usize);

/// The count of a handle that is not in use.
const FREE: u32 = u32::MAX;

/// The references to each handle.
static REFS: [AtomicU32; MAX_OPEN] = [const { AtomicU32::new(FREE) }; MAX_OPEN];

/// Takes a free handle, with one reference, if there is one.
pub(crate) fn take() -> Option<u8> {
    REFS.iter()
        .position(|refs| {
            refs.compare_exchange(FREE, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        })
        .map(|handle| handle as u8)
}

/// Makes `handle`, whose references are gone, free to be taken again.
pub(crate) fn free(handle: u8) {
    if let Some(refs) = REFS.get(handle as usize) {
        refs.store(FREE, Ordering::Release);
    }
}

/// Adds a reference to `handle`, which has one that stays meanwhile.
pub(crate) fn retain(handle: u8) {
    if let Some(refs) = REFS.get(handle as usize) {
        refs.fetch_add(1, Ordering::Relaxed);
    }
}

/// Drops a reference to `handle`; returns whether it was the last one: then the caller must tell
/// the server, and [`free`] the handle.
#[must_use]
pub(crate) fn release(handle: u8) -> bool {
    REFS.get(handle as usize)
        .is_some_and(|refs| refs.fetch_sub(1, Ordering::AcqRel) == 1)
}
