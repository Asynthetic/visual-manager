//! What a frame of a playing video is for GPUI, and how it gets on the screen.

use std::path::PathBuf;

use gpui::{Bounds, Pixels, Window};

#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "linux")]
pub use linux::*;

/// GPUI draws the surfaces of the system without copying them.
#[cfg(target_os = "macos")]
mod macos {
    use gpui::{px, size};
    use visual_manager_core::playback::MAX_SURFACE_PIXELS;
    use visual_manager_video::player::{Options, blank};
    pub use visual_manager_video::player::{Picture, Player, SURFACES};

    use super::*;

    pub const MOST_PIXELS: u64 = MAX_SURFACE_PIXELS;
    pub const BITS_PER_PIXEL: u64 = 12;
    /// Metal may still have textures of a closed player.
    pub const KEEPS_FRAMES: bool = true;

    pub fn open(path: PathBuf, max_pixel: u32, turn: u8) -> Player {
        let options = Options {
            max_pixel,
            turn,
            ..Options::default()
        };
        Player::open(path, options)
    }

    /// Returns whether there is something to see. Surfaces must stay outside of
    /// layers: within one, they would cover all that is painted after them.
    pub fn paint(picture: &Picture, area: Bounds<Pixels>, window: &mut Window) -> bool {
        window.paint_surface(area, picture.surface.clone());
        true
    }

    /// Makes Metal let go of the frames of a closed player.
    pub fn flush(origin: gpui::Point<Pixels>, window: &mut Window) {
        if let Ok(blank) = blank() {
            window.paint_surface(Bounds::new(origin, size(px(1.0), px(1.0))), blank);
        }
    }
}

/// GPUI has no surfaces here, so each frame is an image of its own. That one is copied
/// twice on the main thread and once by the GPU, and gone with the first frame of the
/// window that does not show it.
#[cfg(target_os = "linux")]
mod linux {
    use gpui::Corners;
    use visual_manager_core::cache;
    pub use visual_manager_video::player::SURFACES;
    use visual_manager_video::player::{self, Options};

    use super::*;
    use crate::loader::{self, Image};

    pub type Player = player::Player<Image>;
    pub type Picture = player::Picture<Image>;

    /// Those of a frame of 1080p, which costs a millisecond to show. One in 4K has four
    /// times as many to copy.
    pub const MOST_PIXELS: u64 = 1920 * 1080;
    pub const BITS_PER_PIXEL: u64 = 32;
    pub const KEEPS_FRAMES: bool = false;

    pub fn open(path: PathBuf, max_pixel: u32, turn: u8) -> Player {
        Player::open(path, Options { max_pixel, turn }, image)
    }

    fn image(width: u32, height: u32, bgra: Vec<u8>) -> Image {
        let picture = cache::Picture {
            width,
            height,
            bgra,
        };
        loader::image(picture).expect("four bytes for each pixel")
    }

    /// Returns whether there is something to see. The only failure is a full image
    /// atlas.
    pub fn paint(picture: &Picture, area: Bounds<Pixels>, window: &mut Window) -> bool {
        let (corners, image) = (Corners::default(), picture.surface.clone());
        window
            .paint_image(area, area, corners, image, 0, false)
            .is_ok()
    }

    pub fn flush(_: gpui::Point<Pixels>, _: &mut Window) {}
}
