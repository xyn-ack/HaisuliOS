// SPDX-License-Identifier: MIT

//! System calls.
//!
//! Dispatches system calls to the kernel's implementations.
//!
//! System calls use the architecture's Linux register convention (the architecture's
//! [`UserRegs`] reads it) and, for files, memory and threads, the architecture's Linux numbers
//! ([`haisuli_abi::nr`]), so that a future libc port is easy; the result is a negative errno on
//! error. POSIX process management is not here: the process server implements it on top of the
//! task control calls. Nor is memory management: the memory system calls go to the memory
//! server ([`task::forward`]), and the calls it makes are in [`memory`].

use crate::arch::{UserContext, UserRegs};
use crate::task::{self, Access, UserPath, Why};
use crate::{clock, device, irq, memory, serial, vmm};
use haisuli_abi::errno::{EBADF, EFAULT, ENAMETOOLONG, ENOSYS, ENOTDIR, EPERM, ESPIPE};
use haisuli_abi::fcntl::PATH_MAX;
#[cfg(target_arch = "x86_64")]
use haisuli_abi::fcntl::{AT_FDCWD, AT_REMOVEDIR};
use haisuli_abi::nr;
use haisuli_abi::{console, mm, vfs};

/// Called by the architecture's system call entry with the saved user registers; the result
/// goes back to the thread with [`UserRegs::set_return`].
///
/// On the way back to user mode it takes the last step of [`task::return_to_user`]: the
/// thread may end, wait, or enter its pending upcall, which redirects `f` to a handler.
pub(crate) extern "C" fn syscall_dispatch(f: &mut UserContext) {
    let nr = f.syscall_nr();
    let args = f.syscall_args();
    let [a0, a1, a2, a3, a4, a5] = args;
    let ret: i64 = match nr {
        nr::READ => sys_read(a0, a1, a2),
        nr::WRITE => sys_write(a0, a1, a2),
        #[cfg(target_arch = "x86_64")]
        nr::OPEN => sys_openat(AT_FDCWD, a0, a1),
        nr::OPENAT => sys_openat(a0, a1, a2),
        nr::CLOSE => task::close(a0),
        nr::DUP => task::dup(a0, 0),
        #[cfg(target_arch = "x86_64")]
        nr::DUP2 => task::dup2(a0, a1),
        nr::DUP3 => task::dup3(a0, a1, a2),
        nr::FCNTL => task::fcntl(a0, a1, a2),
        nr::GETDENTS64 => sys_getdents64(a0, a1, a2),
        nr::LSEEK => sys_lseek(a0, a1, a2),
        nr::MKDIRAT => sys_path(vfs::OP_MKDIR, a0, a1, 0),
        nr::UNLINKAT => sys_path(vfs::OP_UNLINK, a0, a1, a2),
        #[cfg(target_arch = "x86_64")]
        nr::MKDIR => sys_path(vfs::OP_MKDIR, AT_FDCWD, a0, 0),
        #[cfg(target_arch = "x86_64")]
        nr::RMDIR => sys_path(vfs::OP_UNLINK, AT_FDCWD, a0, AT_REMOVEDIR),
        #[cfg(target_arch = "x86_64")]
        nr::UNLINK => sys_path(vfs::OP_UNLINK, AT_FDCWD, a0, 0),
        nr::MMAP => task::forward(mm::OP_MMAP, args),
        nr::MUNMAP => task::forward(mm::OP_MUNMAP, args),
        nr::MPROTECT => task::forward(mm::OP_MPROTECT, args),
        nr::BRK => task::forward(mm::OP_BRK, args),
        nr::SCHED_YIELD => task::yield_now(),
        nr::CLONE => task::clone(f, a0, a1),
        nr::EXIT => task::thread_exit(),
        nr::GETTID => task::gettid(),
        nr::GETCPU => task::getcpu(a0, a1),
        nr::CLOCK_GETTIME => clock::clock_gettime(a0, a1),
        nr::SCHED_GETAFFINITY => task::sched_getaffinity(a0, a1, a2),
        nr::RT_SIGRETURN => task::rt_sigreturn(f),
        nr::IPC_SEND => task::ipc_send(a0, a1, a2),
        nr::IPC_RECV => task::ipc_recv(a0),
        nr::IPC_CALL => task::ipc_call(a0, a1, a2, a3, Access::ReadWrite, false),
        nr::IPC_REPLY => task::ipc_reply(a0, a1),
        nr::IPC_READ => task::ipc_transfer(a0, a1, a2, a3, false),
        nr::IPC_WRITE => task::ipc_transfer(a0, a1, a2, a3, true),
        nr::IPC_REPLY_RECV => task::ipc_reply_recv(a0, a1, a2),
        nr::IRQ_BIND => irq::bind(a0),
        nr::IRQ_ACK => irq::ack(a0),
        nr::SVC_REGISTER => task::svc_register(a0),
        nr::SVC_LOOKUP => task::svc_lookup(a0),
        nr::SVC_WAIT => task::svc_wait(a0),
        nr::DEBUG_LOG => sys_debug_log(a0, a1),
        nr::SERIAL_WRITE => sys_serial_write(a0, a1),
        nr::TASK_SELF => task::current_tid() as i64,
        nr::TASK_EXIT => task::end_current(Why::Exit),
        nr::TASK_FORK => task::task_fork(a0, a1),
        nr::TASK_KILL => task::task_kill(a0),
        nr::TASK_STOP => task::task_stop(a0),
        nr::TASK_CONT => task::task_cont(a0),
        nr::TASK_UPCALL => task::task_upcall(a0, a1),
        nr::TASK_INFO => task::task_info(a0, a1, a2),
        nr::TASK_EXEC => task::task_exec(a0, a1, a2),
        nr::TASK_SPAWN => task::task_spawn(a0, a1),
        nr::TASK_SPACE => task::task_space(a0),
        nr::POWER_OFF => task::power_off(),
        nr::DEVICE_INFO => device::info(a0, a1, a2),
        nr::DEVICE_GRANT => device::grant(a0),
        nr::VM_SPACE_NEW => memory::space_new(a0),
        nr::VM_SPACE_DESTROY => memory::space_destroy(a0, a1, a2),
        nr::VM_MAP => memory::map(a0, a1, a2, a3, a4, a5),
        nr::VM_UNMAP => memory::unmap(a0, a1, a2, a3),
        nr::VM_PROTECT => memory::protect(a0, a1, a2, a3),
        nr::VM_WALK => memory::walk(a0, a1, a2, a3, a4),
        nr::VM_MAP_DEVICE => memory::map_device(a0, a1, a2, a3),
        nr::VM_COPY => memory::copy(a0, a1, a2, a3, a4, a5),
        nr::FRAME_WRITE => memory::frame_write(a0, a1, a2, a3, a4),
        nr::MEM_RANGES => memory::mem_ranges(a0, a1),
        nr::MODULE_INFO => memory::module_info(a0, a1),
        nr::MODULE_READ => memory::module_read(a0, a1, a2, a3),
        _ => -ENOSYS,
    };
    f.set_return(ret);
    task::return_to_user(f, Some(nr));
}

/// Reads from a file descriptor (the `read` system call).
///
/// Files live in the file system server and the terminal in the console server, so a read is
/// forwarded there as an IPC call, which lets the server only write into the buffer: the caller's
/// other memory, and what the buffer held before, stay out of its reach.
fn sys_read(fd: u64, buf: u64, len: u64) -> i64 {
    let Some(file) = task::description(fd) else {
        return -EBADF;
    };
    if len == 0 {
        return 0;
    }
    if file.is_console() {
        task::console_call(console::OP_READ, buf, len, Access::WriteOnly)
    } else {
        task::file_call(vfs::OP_READ, &file, buf, len, Access::WriteOnly)
    }
}

/// Writes to a file descriptor (the `write` system call; see [`sys_read`]).
///
/// The server may only read the buffer of a forwarded write.
fn sys_write(fd: u64, buf: u64, len: u64) -> i64 {
    let Some(file) = task::description(fd) else {
        return -EBADF;
    };
    if len == 0 {
        return 0;
    }
    if file.is_console() {
        task::console_call(console::OP_WRITE, buf, len, Access::ReadOnly)
    } else {
        task::file_call(vfs::OP_WRITE, &file, buf, len, Access::ReadOnly)
    }
}

/// Opens a file (the `openat` system call, and x86_64's `open`); `path` is NUL-terminated.
///
/// A relative `path` starts at directory `dirfd`, or at the root for
/// `AT_FDCWD`: there is no current directory.
fn sys_openat(dirfd: u64, path: u64, flags: u64) -> i64 {
    match user_path(path) {
        Ok(path) => task::openat(dirfd, &path, flags),
        Err(e) => e,
    }
}

/// Has the file system server do `op` on a path (the `mkdirat` and `unlinkat` system calls, and
/// x86_64's `mkdir`, `rmdir` and `unlink`); `dirfd` and `path` are as for [`sys_openat`].
fn sys_path(op: u64, dirfd: u64, path: u64, flags: u64) -> i64 {
    match user_path(path) {
        Ok(path) => task::path_call(op, dirfd, &path, flags),
        Err(e) => e,
    }
}

/// Moves a file's offset (the `lseek` system call).
fn sys_lseek(fd: u64, offset: u64, whence: u64) -> i64 {
    match task::description(fd) {
        None => -EBADF,
        Some(file) if file.is_console() => -ESPIPE,
        Some(file) => task::file_seek(&file, offset, whence),
    }
}

/// Reads directory entries (the `getdents64` system call; see [`sys_read`]).
fn sys_getdents64(fd: u64, buf: u64, len: u64) -> i64 {
    match task::description(fd) {
        None => -EBADF,
        Some(file) if file.is_console() => -ENOTDIR,
        Some(file) => task::file_call(vfs::OP_GETDENTS, &file, buf, len, Access::WriteOnly),
    }
}

/// The NUL-terminated path at user address `ptr`.
///
/// One that is much longer than a path can be is `-ENAMETOOLONG`. It is read in aligned pieces, so
/// it may end right before an unmapped page.
fn user_path(ptr: u64) -> Result<UserPath, i64> {
    /// Longest path that is passed on: normalised, it may be shorter.
    const MAX: usize = 2 * PATH_MAX;
    /// Bytes read at a time: a page is a multiple of it.
    const PIECE: usize = 64;
    let mut absolute = false;
    let mut len = 0;
    while len <= MAX {
        let at = ptr.wrapping_add(len as u64);
        let mut piece = [0u8; PIECE];
        let piece = &mut piece[at as usize % PIECE..];
        if !task::copy_in(at, piece) {
            return Err(-EFAULT);
        }
        if len == 0 {
            absolute = piece[0] == b'/';
        }
        if let Some(end) = piece.iter().position(|&b| b == 0) {
            len += end;
            return if len <= MAX {
                Ok(UserPath {
                    at: ptr,
                    len: len as u64,
                    absolute,
                })
            } else {
                Err(-ENAMETOOLONG)
            };
        }
        len += piece.len();
    }
    Err(-ENAMETOOLONG)
}

/// Writes to the kernel debug log (COM1, shared with the kernel's own messages).
///
/// It never blocks, so servers and panic handlers can always report problems.
fn sys_debug_log(buf: u64, len: u64) -> i64 {
    serial_out(buf, len, false)
}

/// Sends bytes out of the serial line as they are (the `serial_write` system call);
/// privileged tasks only (the console server).
fn sys_serial_write(buf: u64, len: u64) -> i64 {
    if !task::current_privileged() {
        return -EPERM;
    }
    serial_out(buf, len, true)
}

/// Writes user memory `buf[..len]` to the serial line as one message: as it is (`raw`), or as
/// log text (`\n` becomes `\r\n`).
fn serial_out(buf: u64, len: u64, raw: bool) -> i64 {
    /// Most bytes one call writes; more is cut off (a log line, not a file).
    const SERIAL_OUT_MAX: u64 = 4096;
    let len = len.min(SERIAL_OUT_MAX);
    if !task::user_buffer(buf, len, false) {
        return -EFAULT;
    }
    let space = task::current_space();
    let mut chunk = [0u8; 256];
    let mut done = 0;
    let mut log = serial::lock(); // One message, even from several CPUs at once.
    while done < len {
        let n = (len - done).min(chunk.len() as u64) as usize;
        if !vmm::copy_from_user(space, buf + done, &mut chunk[..n]) {
            return -EFAULT;
        }
        if raw {
            log.write_raw(&chunk[..n]);
        } else {
            log.write_bytes(&chunk[..n]);
        }
        done += n as u64;
    }
    len as i64
}
