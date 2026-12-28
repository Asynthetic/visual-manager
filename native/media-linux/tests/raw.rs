//! RAW files, which are put together from the fixtures that core shares.
#![cfg(target_os = "linux")]

use std::{fs, sync::atomic::AtomicBool};

use visual_manager_media_linux::{self as media, Format};

#[path = "../../core/tests/support/raw.rs"]
#[allow(dead_code)]
mod raw;

#[test]
fn a_hand_made_jpeg_is_a_real_one() {
    let path = std::env::temp_dir().join(format!("vm-hand-made-{}.jpg", std::process::id()));
    // The last size needs bits that fill up the last byte.
    for (width, height) in [(600, 400), (300, 200), (257, 9)] {
        fs::write(&path, raw::jpeg(width, height)).unwrap();
        let cancelled = AtomicBool::new(false);
        let probe = media::probe(&path, &cancelled);
        let pixels = media::decode(&path, 600, &cancelled);
        fs::remove_file(&path).unwrap();
        assert_eq!(probe.unwrap().format, Format::Jpeg);
        let pixels = pixels.unwrap();
        assert_eq!((pixels.width, pixels.height), (width, height));
        let gray = [128, 128, 128, 255];
        assert!(pixels.bgra.as_chunks::<4>().0.iter().all(|&at| at == gray));
    }
}
