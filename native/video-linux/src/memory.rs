//! What the allocator does with freed blocks of the size of a frame.
//!
//! glibc learns from the first ones not to ask the system for each, and keeps them for every
//! thread that has decoded something: 1.9 GiB after the still frames of 79 films in 4K. A
//! fixed limit prevents that. While a film plays, the opposite is better, since a new block
//! for each frame costs the thread that paints 2 ms.

use std::sync::{Mutex, PoisonError};

static PLAYERS: Mutex<usize> = Mutex::new(0);

/// Has large blocks go back to the system as soon as they are freed, except while a film
/// is open. For the start of a program. Takes precedence over `GLIBC_TUNABLES`.
pub fn give_back() {
    let players = PLAYERS.lock().unwrap_or_else(PoisonError::into_inner);
    if *players == 0 {
        keep(false);
    }
}

/// Keeps the blocks of frames for as long as it exists. Belongs to the player and not to its
/// thread, which can wait for a disk without end.
pub(crate) struct Kept(());

impl Kept {
    pub(crate) fn new() -> Self {
        let mut players = PLAYERS.lock().unwrap_or_else(PoisonError::into_inner);
        *players += 1;
        keep(true);
        Self(())
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let mut players = PLAYERS.lock().unwrap_or_else(PoisonError::into_inner);
        *players -= 1;
        if *players == 0 {
            keep(false);
        }
    }
}

fn keep(frames: bool) {
    // The first number is the most that glibc would learn by itself. The second is about
    // what is free at the end of a heap: two frames of 1080p and a little more. Each thread
    // may have so much, and `Trim` does not reach it.
    #[cfg(target_env = "gnu")]
    let (largest, end) = if frames {
        (32 << 20, 18 << 20)
    } else {
        (1 << 20, 2 << 20)
    };
    // SAFETY: these store numbers, for which they wait for the lock of the main heap.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, largest);
        libc::mallopt(libc::M_TRIM_THRESHOLD, end);
    }
    #[cfg(not(target_env = "gnu"))]
    let _ = frames;
}

/// Returns the gaps between used blocks to the system when it is dropped. Later blocks use
/// them again, and then they keep their memory until the next film is closed. Threads that
/// allocate wait meanwhile. That is longer the more free blocks there are: up to 2.3 ms in
/// the app with 2,000 photos and 2,300 blocks, but 17 ms with 20,000.
pub(crate) struct Trim;

impl Drop for Trim {
    fn drop(&mut self) {
        // SAFETY: may be called at any time, and touches only free memory.
        #[cfg(target_env = "gnu")]
        unsafe {
            libc::malloc_trim(0);
        }
    }
}
