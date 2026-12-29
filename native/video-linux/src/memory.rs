//! What the allocator does with freed blocks of the size of a frame.
//!
//! glibc learns from the first ones not to ask the system for each, and keeps them for every
//! thread that has decoded something: 1.9 GiB after the still frames of 79 films in 4K. A
//! fixed limit prevents that. While a film plays, the opposite is better, since a new block
//! for each frame costs the thread that paints 2 ms.

use std::sync::{Mutex, PoisonError};

static PLAYERS: Mutex<usize> = Mutex::new(0);

/// Has large blocks go back to the system as soon as they are freed, except while a film
/// plays. For the start of a program.
pub fn give_back() {
    let players = PLAYERS.lock().unwrap_or_else(PoisonError::into_inner);
    if *players == 0 {
        keep_up_to(1 << 20);
    }
}

/// Keeps blocks for as long as it exists.
pub(crate) struct Kept(());

impl Kept {
    pub(crate) fn new() -> Self {
        let mut players = PLAYERS.lock().unwrap_or_else(PoisonError::into_inner);
        *players += 1;
        // The largest value that glibc takes.
        keep_up_to(32 << 20);
        Self(())
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let mut players = PLAYERS.lock().unwrap_or_else(PoisonError::into_inner);
        *players -= 1;
        if *players == 0 {
            // The gaps that the film leaves are used again, and stay as large as they are.
            keep_up_to(1 << 20);
        }
        drop(players);
        trim();
    }
}

fn keep_up_to(bytes: i32) {
    // SAFETY: these only store numbers, as glibc does by itself in `free`.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, bytes);
        // What is free at the end of a heap, in the proportion that glibc uses.
        libc::mallopt(libc::M_TRIM_THRESHOLD, bytes * 2);
    }
    #[cfg(not(target_env = "gnu"))]
    let _ = bytes;
}

/// Returns to the system what this process has freed. Threads that allocate wait meanwhile.
/// That is longer the more free blocks there are: up to 2.3 ms in the app with 2,000 photos
/// and 2,300 blocks, but 17 ms with 20,000.
fn trim() {
    // SAFETY: may be called at any time, and touches only free memory.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
}
