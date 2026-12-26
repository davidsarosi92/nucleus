// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! How much of its stack a thread has left: what bounds a recursion that
//! a user writes (a stored function that calls itself), on a thread of
//! ours or of the program that embeds us.  (PostgreSQL's
//! `max_stack_depth` measures so too, against a setting; here the system
//! says how large the stack is.)

use std::cell::Cell;

thread_local! {
    /// The lowest address of the thread's stack, once asked (1: the system
    /// does not say).
    static LOWEST: Cell<usize> = const { Cell::new(0) };
}

/// The bytes the thread's stack has left, `None` where the system does not
/// say how large it is.
#[inline(never)]
pub fn left() -> Option<usize> {
    let here = 0u8;
    let here = std::hint::black_box(&raw const here) as usize;
    let lowest = LOWEST.with(|l| {
        if l.get() == 0 {
            l.set(sys::lowest().filter(|a| *a > 1).unwrap_or(1));
        }
        l.get()
    });
    (lowest != 1).then(|| here.saturating_sub(lowest))
}

#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
mod sys {
    use std::ffi::c_void;

    unsafe extern "C" {
        fn pthread_self() -> *mut c_void;
        fn pthread_get_stackaddr_np(thread: *mut c_void) -> *mut c_void;
        fn pthread_get_stacksize_np(thread: *mut c_void) -> usize;
    }

    pub fn lowest() -> Option<usize> {
        // SAFETY: the calling thread's own handle, which both only read.
        // The address is the stack's highest.
        let (top, size) = unsafe {
            let me = pthread_self();
            (pthread_get_stackaddr_np(me), pthread_get_stacksize_np(me))
        };
        (top as usize).checked_sub(size)
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[allow(unsafe_code)]
mod sys {
    use std::ffi::{c_int, c_ulong, c_void};

    /// Room for a `pthread_attr_t`: 64 bytes at most on the systems there
    /// are (glibc's on aarch64).
    #[repr(C, align(16))]
    struct Attributes([u8; 256]);

    // (`pthread_t` is a word on each: `unsigned long`, `long`, a pointer.)
    unsafe extern "C" {
        fn pthread_self() -> c_ulong;
        fn pthread_getattr_np(thread: c_ulong, attr: *mut Attributes) -> c_int;
        fn pthread_attr_getstack(
            attr: *const Attributes,
            lowest: *mut *mut c_void,
            size: *mut usize,
        ) -> c_int;
        fn pthread_attr_destroy(attr: *mut Attributes) -> c_int;
    }

    pub fn lowest() -> Option<usize> {
        let mut attr = Attributes([0; 256]);
        let mut lowest = std::ptr::null_mut();
        let mut size = 0;
        // SAFETY: `attr` has room for the attributes, which the first call
        // fills and the last frees; the second writes the two words given.
        let found = unsafe {
            if pthread_getattr_np(pthread_self(), &raw mut attr) != 0 {
                return None;
            }
            let r = pthread_attr_getstack(&raw const attr, &raw mut lowest, &raw mut size);
            pthread_attr_destroy(&raw mut attr);
            r == 0
        };
        found.then_some(lowest as usize)
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod sys {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadStackLimits(low: *mut usize, high: *mut usize);
    }

    pub fn lowest() -> Option<usize> {
        let (mut low, mut high) = (0, 0);
        // SAFETY: it writes the two words given.
        unsafe { GetCurrentThreadStackLimits(&raw mut low, &raw mut high) };
        Some(low)
    }
}

#[cfg(not(any(
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android",
    windows
)))]
mod sys {
    pub fn lowest() -> Option<usize> {
        None
    }
}

#[cfg(test)]
mod tests {
    /// On a thread of a known size, and less the deeper it is.
    #[test]
    #[cfg_attr(target_os = "wasi", ignore = "no threads")]
    fn of_a_thread() {
        #[inline(never)]
        fn deeper(n: usize) -> Option<usize> {
            let room = std::hint::black_box([n as u8; 4096]);
            let left = if n == 0 { super::left() } else { deeper(n - 1) };
            std::hint::black_box(&room);
            left
        }
        let size = 4 << 20;
        let run = move || {
            let Some(here) = super::left() else { return };
            assert!((size / 2..=size + (1 << 20)).contains(&here), "{here}");
            let below = deeper(100).unwrap();
            assert!(here - below >= 100 * 4096, "{here} {below}");
        };
        let t = std::thread::Builder::new().stack_size(size);
        t.spawn(run).unwrap().join().unwrap();
    }
}
