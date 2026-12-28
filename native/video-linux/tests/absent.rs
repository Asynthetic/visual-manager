//! Alone in its binary, because whether FFmpeg is there is found out only once.
#![cfg(target_os = "linux")]

#[path = "support/mod.rs"]
#[allow(dead_code)]
mod support;

use std::sync::atomic::AtomicBool;

use visual_manager_video_linux::{MediaError, details, poster, probe, supported};

#[test]
fn without_ffmpeg_a_video_only_has_no_preview() {
    // SAFETY: no other thread reads the environment, since this is the only test.
    unsafe { std::env::set_var("VISUAL_MANAGER_VIDEO", "off") };
    let path = support::fixture("h264.mp4");
    let cancelled = AtomicBool::new(false);
    assert!(supported(&path));
    assert_eq!(probe(&path, &cancelled), Err(MediaError::Unsupported));
    let unsupported = Some(MediaError::Unsupported);
    assert_eq!(details(&path, &cancelled).err(), unsupported);
    assert_eq!(poster(&path, 64, &cancelled).err(), unsupported);
    // A decoder is not needed to say that there is no file.
    let missing = MediaError::Unavailable(std::io::ErrorKind::NotFound);
    let nowhere = support::fixture("missing.mp4");
    assert_eq!(poster(&nowhere, 64, &cancelled).err(), Some(missing));
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    assert!(!maps.contains("libavcodec"));
}
