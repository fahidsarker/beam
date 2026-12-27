//! Measures how much memory the tests use, to prove that files are not read into memory.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Held by tests that use a lot of memory, so that they aren't measured together.
pub static LARGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Measured;

static USED: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: Measured = Measured;

// SAFETY: everything is passed on to the system's allocator.
unsafe impl GlobalAlloc for Measured {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let used = USED.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        MOST.fetch_max(used, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        USED.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(pointer, layout) }
    }
}

/// Starts measuring. The returned function says how many bytes were in use at most since then, on
/// top of what was in use at the start. That includes other tests that run at the same time.
pub fn measure() -> impl Fn() -> usize {
    let before = USED.load(Ordering::Relaxed);
    MOST.store(before, Ordering::Relaxed);
    move || MOST.load(Ordering::Relaxed).saturating_sub(before)
}
