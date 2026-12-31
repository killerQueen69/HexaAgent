//! Async-signal-safe Unix termination signal (`SIGINT`/`SIGTERM`) bridge to the UI event loop.
use std::{
    ffi::{c_int, c_void},
    sync::atomic::{AtomicI32, Ordering},
    thread,
};
use tao::event_loop::EventLoopProxy;

const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;
const F_SETFD: c_int = 2;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const FD_CLOEXEC: c_int = 1;
#[cfg(target_os = "macos")]
const O_NONBLOCK: c_int = 0x0004;
#[cfg(target_os = "linux")]
const O_NONBLOCK: c_int = 0x0800;

static SIGNAL_PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);

unsafe extern "C" {
    fn pipe(fds: *mut c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

extern "C" fn handle_signal(sig: c_int) {
    let fd = SIGNAL_PIPE_WRITE.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = sig as u8;
        // SAFETY: `write(2)` is async-signal-safe and `fd` is a non-blocking self-pipe write end.
        let _ = unsafe { write(fd, (&raw const byte).cast(), 1) };
    }
}

pub(super) fn install<T: Send + 'static>(proxy: EventLoopProxy<T>, shutdown_event: T) {
    let mut fds = [-1 as c_int; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    let read_fd = fds[0];
    let write_fd = fds[1];
    // SAFETY: Setting `FD_CLOEXEC` and `O_NONBLOCK` on freshly created pipe descriptors.
    unsafe {
        let _ = fcntl(read_fd, F_SETFD, FD_CLOEXEC);
        let _ = fcntl(write_fd, F_SETFD, FD_CLOEXEC);
        let flags = fcntl(write_fd, F_GETFL);
        if flags >= 0 {
            let _ = fcntl(write_fd, F_SETFL, flags | O_NONBLOCK);
        }
    }
    // Spawn the reader thread before publishing `write_fd` and installing signal handlers,
    // so `write_fd` is never closed while `handle_signal` can observe it.
    if thread::Builder::new()
        .name("unix-signal".into())
        .spawn(move || {
            let mut byte = 0u8;
            loop {
                // SAFETY: Blocking read of 1 byte from our owned self-pipe read descriptor.
                let n = unsafe { read(read_fd, (&raw mut byte).cast(), 1) };
                if n > 0 {
                    let _ = proxy.send_event(shutdown_event);
                    break;
                }
                if n == 0
                    || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break;
                }
            }
            // SAFETY: `read_fd` is exclusively owned by this thread.
            let _ = unsafe { close(read_fd) };
        })
        .is_err()
    {
        // SAFETY: Handler not installed yet; closing both ends is race-free.
        unsafe {
            let _ = close(read_fd);
            let _ = close(write_fd);
        }
        return;
    }
    if SIGNAL_PIPE_WRITE
        .compare_exchange(-1, write_fd, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // Already installed; closing `write_fd` wakes the extra reader thread with EOF.
        // SAFETY: `write_fd` was not published to `SIGNAL_PIPE_WRITE`.
        let _ = unsafe { close(write_fd) };
        return;
    }
    // SAFETY: `handle_signal` only performs an atomic load and async-signal-safe `write(2)`.
    unsafe {
        signal(SIGINT, handle_signal);
        signal(SIGTERM, handle_signal);
    }
}
