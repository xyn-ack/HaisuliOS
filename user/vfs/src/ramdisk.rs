// SPDX-License-Identifier: MIT

//! The boot ramdisk: a ustar (POSIX tar) archive.
//!
//! It is the boot module that is not a program. The server reads it from the kernel piece by piece
//! (`module_read`), and unpacks it into the file system, like Linux's initramfs.

use crate::path::Path;
use crate::{FileSystem, Kind};
use haisuli_rt::abi::errno::EINVAL;
use haisuli_rt::sys;

/// Bytes per block: a header, or a part of a file, which is padded to whole blocks.
const BLOCK: usize = 512;

/// The fields of a header that are read here: offset and length.
const NAME: (usize, usize) = (0, 100);
const SIZE: (usize, usize) = (124, 12);
const MAGIC: (usize, usize) = (257, 5);
const PREFIX: (usize, usize) = (345, 155);
/// Where the type of the entry is, one byte, and its values.
const TYPE: usize = 156;
const TYPE_FILE: u8 = b'0';
const TYPE_FILE_OLD: u8 = 0;
const TYPE_DIR: u8 = b'5';

/// An ELF file, a program, starts with this.
const ELF: [u8; 4] = *b"\x7fELF";

/// Unpacks the ramdisk, if there is one, into `fs`; returns the number of files.
///
/// Entries that are neither files nor directories are skipped, and so are files that do not fit.
pub(crate) fn unpack(fs: &mut impl FileSystem) -> usize {
    let Some(module) = find() else {
        return 0;
    };
    let mut files = 0;
    let mut at = 0;
    let mut header = [0u8; BLOCK];
    while sys::module_read(module, at as u64, &mut header) == Ok(BLOCK) {
        if header.iter().all(|&b| b == 0) {
            break; // The end-of-archive marker.
        }
        let Some(size) = octal(field(&header, SIZE)) else {
            break;
        };
        let data = at + BLOCK;
        at = data + size.next_multiple_of(BLOCK);
        let kind = match header[TYPE] {
            TYPE_FILE | TYPE_FILE_OLD => Kind::File,
            TYPE_DIR => Kind::Dir,
            _ => continue,
        };
        // Ustar splits long paths into prefix + "/" + name.
        let prefix = match field(&header, MAGIC) {
            b"ustar" => field(&header, PREFIX),
            _ => &[],
        };
        let path = Path::parse(&Path::ROOT, prefix)
            .and_then(|dir| Path::parse(&dir, field(&header, NAME)));
        let Ok(path) = path else {
            continue;
        };
        if fs.kind(&path).is_some_and(|k| k != Kind::Dir) || path.is_root() {
            continue;
        }
        if !make_directory(fs, &path.parent()) {
            continue;
        }
        let copied = fs.open(&path, kind).and_then(|node| {
            let mut done = 0;
            while done < size {
                done += fs.write(node, done, size - done, &mut |space| {
                    match sys::module_read(module, (data + done) as u64, space) {
                        Ok(0) => Err(-EINVAL), // The archive ends early.
                        Ok(n) => Ok(n),
                        Err(e) => Err(-e.0),
                    }
                })?;
            }
            Ok(())
        });
        files += usize::from(kind == Kind::File && copied.is_ok());
    }
    files
}

/// Makes sure that `path` is a directory, and so are all the ones it is in: an archive need not
/// list them. Returns whether it is.
fn make_directory(fs: &mut impl FileSystem, path: &Path) -> bool {
    match fs.kind(path) {
        Some(kind) => kind == Kind::Dir,
        None => make_directory(fs, &path.parent()) && fs.open(path, Kind::Dir).is_ok(),
    }
}

/// The index of the boot module that is not a program.
fn find() -> Option<u64> {
    let mut index = 0;
    while sys::module_info(index).is_ok() {
        let mut magic = [0u8; ELF.len()];
        if sys::module_read(index, 0, &mut magic).is_ok() && magic != ELF {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// A field of a header: a string that ends at a NUL, or at the end of the field.
fn field(header: &[u8; BLOCK], (offset, len): (usize, usize)) -> &[u8] {
    let f = &header[offset..offset + len];
    &f[..f.iter().position(|&b| b == 0).unwrap_or(len)]
}

/// A number, in octal digits.
fn octal(field: &[u8]) -> Option<usize> {
    let mut v: usize = 0;
    for &b in field.iter().skip_while(|&&b| b == b' ') {
        match b {
            b'0'..=b'7' => v = v.checked_mul(8)?.checked_add((b - b'0') as usize)?,
            b' ' => break,
            _ => return None,
        }
    }
    Some(v)
}
