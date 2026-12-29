//! Loaded into every test with `LD_PRELOAD`. Records the paths a test
//! opens, lists, checks or runs, so that smartest knows which files the
//! test depends on at run time.
//!
//! `SMARTEST_TRACE` names the file the records are appended to, and
//! `SMARTEST_TRACE_ROOT` the directory that paths have to be in to be
//! recorded. One line per record: `f <path>` for a file, `d <path>` for a
//! directory whose entries were listed. Paths are absolute, but not
//! normalized.
//!
//! This runs inside other programs, in the middle of their calls to libc.
//! It must not allocate, panic, or change `errno`. It is built without the
//! standard library, by `build.rs`.
#![no_std]
#![allow(clippy::missing_safety_doc)]

use core::ffi::{c_char, c_int, c_long, c_uint, c_void};
use core::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    unsafe { abort() }
}

#[link(name = "c")]
unsafe extern "C" {
    fn abort() -> !;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn getenv(name: *const c_char) -> *const c_char;
    fn getcwd(buffer: *mut c_char, size: usize) -> *mut c_char;
    fn readlink(path: *const c_char, buffer: *mut c_char, size: usize) -> isize;
    fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    fn syscall(number: c_long, ...) -> c_long;
    fn __errno_location() -> *mut c_int;
}

const RTLD_NEXT: *mut c_void = -1isize as *mut c_void;
const AT_FDCWD: c_int = -100;
const O_ACCMODE: c_int = 0o3;
const O_WRONLY: c_int = 0o1;
const O_CREAT: c_int = 0o100;
const O_APPEND: c_int = 0o2000;
const O_CLOEXEC: c_int = 0o2000000;
const F_DUPFD_CLOEXEC: c_int = 1030;
const SYS_OPENAT: c_long = if cfg!(target_arch = "x86_64") { 257 } else { 56 };
/// Longer paths are not recorded.
const MAX: usize = 4096;

/// Not looked for yet.
const UNSET: c_int = -2;
/// There is nowhere to write to.
const NONE: c_int = -1;
static TRACE: AtomicI32 = AtomicI32::new(UNSET);

unsafe fn bytes<'a>(text: *const c_char) -> &'a [u8] {
    let mut length = 0;
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        core::slice::from_raw_parts(text.cast(), length)
    }
}

/// The file to write records to. It is opened once per process, with a
/// high number, out of the way of programs that expect certain numbers.
unsafe fn trace() -> c_int {
    let known = TRACE.load(Ordering::Relaxed);
    if known != UNSET {
        return known;
    }
    let path = unsafe { getenv(c"SMARTEST_TRACE".as_ptr()) };
    let mut fd = NONE;
    if !path.is_null() {
        let flags = O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC;
        // A system call, so that it does not come by here again.
        let opened = unsafe { syscall(SYS_OPENAT, AT_FDCWD, path, flags, 0o644) } as c_int;
        if opened >= 0 {
            let moved = unsafe { fcntl(opened, F_DUPFD_CLOEXEC, 1000) };
            if moved >= 0 {
                unsafe { close(opened) };
                fd = moved;
            } else {
                fd = opened;
            }
        }
    }
    match TRACE.compare_exchange(UNSET, fd, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => fd,
        Err(other) => {
            // Another thread was faster.
            if fd >= 0 {
                unsafe { close(fd) };
            }
            other
        }
    }
}

struct Line {
    buffer: [u8; 2 * MAX + 8],
    length: usize,
}

impl Line {
    fn push(&mut self, bytes: &[u8]) -> bool {
        if self.length + bytes.len() > self.buffer.len() {
            return false;
        }
        self.buffer[self.length..self.length + bytes.len()].copy_from_slice(bytes);
        self.length += bytes.len();
        true
    }
}

/// Record that `path` was used, as seen from the directory `dirfd`.
unsafe fn record(kind: u8, dirfd: c_int, path: *const c_char) {
    if path.is_null() {
        return;
    }
    let errno = unsafe { *__errno_location() };
    unsafe { record_path(kind, dirfd, bytes(path)) };
    unsafe { *__errno_location() = errno };
}

unsafe fn record_path(kind: u8, dirfd: c_int, path: &[u8]) {
    // A program that is looked up in `PATH`.
    if kind == b'p' && !path.contains(&b'/') {
        return;
    }
    let kind = if kind == b'p' { b'f' } else { kind };
    let fd = unsafe { trace() };
    if fd < 0 || path.is_empty() || path.len() > MAX || path.contains(&b'\n') {
        return;
    }
    let mut line = Line { buffer: [0; 2 * MAX + 8], length: 0 };
    line.push(&[kind, b' ']);
    let start = line.length;
    if path[0] != b'/' {
        // Relative to the current directory, or to an open one.
        let rest = &mut line.buffer[start..start + MAX];
        let length = if dirfd == AT_FDCWD {
            if unsafe { getcwd(rest.as_mut_ptr().cast(), MAX) }.is_null() {
                return;
            }
            rest.iter().position(|&byte| byte == 0).unwrap_or(0)
        } else {
            let mut link = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0\0";
            let mut digits = [0u8; 10];
            let (mut count, mut number) = (0, dirfd.max(0) as u32);
            loop {
                digits[count] = b'0' + (number % 10) as u8;
                count += 1;
                number /= 10;
                if number == 0 {
                    break;
                }
            }
            for index in 0..count {
                link[14 + index] = digits[count - 1 - index];
            }
            let length = unsafe { readlink(link.as_ptr().cast(), rest.as_mut_ptr().cast(), MAX) };
            if length <= 0 { 0 } else { length as usize }
        };
        if length == 0 || line.buffer[start] != b'/' {
            return;
        }
        line.length = start + length;
        if !line.push(b"/") {
            return;
        }
    }
    if !line.push(path) {
        return;
    }
    // Only what is below the root is of interest.
    let root = unsafe { getenv(c"SMARTEST_TRACE_ROOT".as_ptr()) };
    if !root.is_null() {
        let root = unsafe { bytes(root) };
        let full = &line.buffer[start..line.length];
        let below = full.len() >= root.len()
            && &full[..root.len()] == root
            && (full.len() == root.len() || full[root.len()] == b'/');
        if !below {
            return;
        }
    }
    if !line.push(b"\n") {
        return;
    }
    // One write per record: with O_APPEND, records of threads and of
    // child processes do not mix.
    unsafe { write(fd, line.buffer.as_ptr().cast(), line.length) };
}

/// Create the trace file when the library is loaded, so that a missing
/// file means that the library was not loaded.
#[used]
#[unsafe(link_section = ".init_array")]
static LOADED: unsafe extern "C" fn() = loaded;

unsafe extern "C" fn loaded() {
    unsafe { trace() };
}

/// The function of the same name that would be called if this library
/// was not there.
macro_rules! next {
    ($name:ident: $type:ty) => {{
        static NEXT: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
        let mut pointer = NEXT.load(Ordering::Relaxed);
        if pointer.is_null() {
            let name = concat!(stringify!($name), "\0");
            pointer = unsafe { dlsym(RTLD_NEXT, name.as_ptr().cast()) };
            if pointer.is_null() {
                unsafe { abort() }
            }
            NEXT.store(pointer, Ordering::Relaxed);
        }
        unsafe { core::mem::transmute::<*mut c_void, $type>(pointer) }
    }};
}

/// A wrapper that records its path and calls the real function.
macro_rules! wrap {
    ($kind:literal, $dirfd:expr, $path:ident, fn $name:ident($($arg:ident: $type:ty),*) -> $ret:ty) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($arg: $type),*) -> $ret {
            unsafe { record($kind, $dirfd, $path) };
            let next = next!($name: unsafe extern "C" fn($($type),*) -> $ret);
            unsafe { next($($arg),*) }
        }
    };
}

// `open` takes its mode as a variable argument. On x86_64 and aarch64 it
// is passed like a fixed one, so it can be handed on as such.
macro_rules! wrap_open {
    ($($name:ident)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(path: *const c_char, flags: c_int, mode: c_uint) -> c_int {
            // A file that is only written to is not an input.
            if flags & O_ACCMODE != O_WRONLY {
                unsafe { record(b'f', AT_FDCWD, path) };
            }
            let next = next!($name: unsafe extern "C" fn(*const c_char, c_int, c_uint) -> c_int);
            unsafe { next(path, flags, mode) }
        }
    )*};
}

macro_rules! wrap_openat {
    ($($name:ident)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            dirfd: c_int,
            path: *const c_char,
            flags: c_int,
            mode: c_uint,
        ) -> c_int {
            if flags & O_ACCMODE != O_WRONLY {
                unsafe { record(b'f', dirfd, path) };
            }
            let next =
                next!($name: unsafe extern "C" fn(c_int, *const c_char, c_int, c_uint) -> c_int);
            unsafe { next(dirfd, path, flags, mode) }
        }
    )*};
}

wrap_open!(open open64);
wrap_openat!(openat openat64);

macro_rules! wrap_fopen {
    ($($name:ident)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(path: *const c_char, mode: *const c_char) -> *mut c_void {
            // "w" and "a" without "+" only write.
            let reads = mode.is_null() || unsafe {
                let mode = bytes(mode);
                mode.first() == Some(&b'r') || mode.contains(&b'+')
            };
            if reads {
                unsafe { record(b'f', AT_FDCWD, path) };
            }
            let next =
                next!($name: unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void);
            unsafe { next(path, mode) }
        }
    )*};
}

wrap_fopen!(fopen fopen64);

wrap!(b'd', AT_FDCWD, path, fn opendir(path: *const c_char) -> *mut c_void);

type Buf = *mut c_void;
wrap!(b'f', AT_FDCWD, path, fn stat(path: *const c_char, buf: Buf) -> c_int);
wrap!(b'f', AT_FDCWD, path, fn stat64(path: *const c_char, buf: Buf) -> c_int);
wrap!(b'f', AT_FDCWD, path, fn lstat(path: *const c_char, buf: Buf) -> c_int);
wrap!(b'f', AT_FDCWD, path, fn lstat64(path: *const c_char, buf: Buf) -> c_int);
wrap!(b'f', dirfd, path, fn fstatat(dirfd: c_int, path: *const c_char, buf: Buf, flags: c_int) -> c_int);
wrap!(b'f', dirfd, path, fn fstatat64(dirfd: c_int, path: *const c_char, buf: Buf, flags: c_int) -> c_int);
wrap!(b'f', dirfd, path, fn statx(dirfd: c_int, path: *const c_char, flags: c_int, mask: c_uint, buf: Buf) -> c_int);
wrap!(b'f', AT_FDCWD, path, fn access(path: *const c_char, mode: c_int) -> c_int);
wrap!(b'f', dirfd, path, fn faccessat(dirfd: c_int, path: *const c_char, mode: c_int, flags: c_int) -> c_int);
// What `stat` and its kin were before glibc 2.33.
wrap!(b'f', AT_FDCWD, path, fn __xstat(version: c_int, path: *const c_char, buf: Buf) -> c_int);
wrap!(b'f', AT_FDCWD, path, fn __xstat64(version: c_int, path: *const c_char, buf: Buf) -> c_int);
wrap!(b'f', AT_FDCWD, path, fn __lxstat(version: c_int, path: *const c_char, buf: Buf) -> c_int);
wrap!(b'f', AT_FDCWD, path, fn __lxstat64(version: c_int, path: *const c_char, buf: Buf) -> c_int);
wrap!(b'f', dirfd, path, fn __fxstatat(version: c_int, dirfd: c_int, path: *const c_char, buf: Buf, flags: c_int) -> c_int);
wrap!(b'f', dirfd, path, fn __fxstatat64(version: c_int, dirfd: c_int, path: *const c_char, buf: Buf, flags: c_int) -> c_int);

// Programs and scripts that are run. Those found through `PATH` have no
// directory in their name, and are not below the root anyway.
type Args = *const *const c_char;
wrap!(b'f', AT_FDCWD, path, fn execve(path: *const c_char, argv: Args, envp: Args) -> c_int);
wrap!(b'f', AT_FDCWD, path, fn execv(path: *const c_char, argv: Args) -> c_int);
wrap!(b'p', AT_FDCWD, path, fn execvp(path: *const c_char, argv: Args) -> c_int);
wrap!(b'p', AT_FDCWD, path, fn execvpe(path: *const c_char, argv: Args, envp: Args) -> c_int);
wrap!(b'f', AT_FDCWD, path, fn posix_spawn(pid: *mut c_int, path: *const c_char, actions: *const c_void, attributes: *const c_void, argv: Args, envp: Args) -> c_int);
wrap!(b'p', AT_FDCWD, path, fn posix_spawnp(pid: *mut c_int, path: *const c_char, actions: *const c_void, attributes: *const c_void, argv: Args, envp: Args) -> c_int);
