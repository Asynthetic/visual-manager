//! Converts pixels to sRGB.

use std::sync::Arc;

use moxcms::{ColorProfile, DataColorSpace, Layout, Transform8BitExecutor, TransformOptions};
use visual_manager_core::{details::profile_name, raw::Preview};

use crate::jpeg::Header;

/// Converts tight RGBA in place. A profile that is damaged or does not describe
/// RGB is ignored, so its pixels are shown as if they were sRGB.
pub fn to_srgb(rgba: &mut [u8], width: usize, profile: &[u8]) {
    if let Some(transform) = transform(profile) {
        convert(rgba, width, &*transform);
    }
}

/// Converts tight RGBA in place, whose colors are Adobe RGB without a profile
/// that says so.
pub fn adobe_to_srgb(rgba: &mut [u8], width: usize) {
    if let Some(transform) = transform_from(&ColorProfile::new_adobe_rgb()) {
        convert(rgba, width, &*transform);
    }
}

/// What the colors of a preview are converted from, in the words of macOS. Without
/// any profile, it depends on what the RAW file says about them.
pub fn describe(header: &Header, preview: &Preview) -> String {
    const SRGB: &str = "sRGB IEC61966-2.1";
    let usable = header.profile.as_deref();
    match usable.filter(|profile| transform(profile).is_some()) {
        Some(profile) => profile_name(profile).unwrap_or_else(|| "Embedded, without a name".into()),
        None if header.has_profile => format!("{SRGB} (embedded profile not usable)"),
        None if preview.adobe_rgb => "Adobe RGB (1998)".into(),
        None if preview.prophoto_rgb => format!("{SRGB} (the file says ProPhoto RGB)"),
        None => SRGB.into(),
    }
}

/// How to convert from a profile, if it can be used.
fn transform(profile: &[u8]) -> Option<Arc<Transform8BitExecutor>> {
    transform_from(&ColorProfile::new_from_slice(profile).ok()?)
}

fn transform_from(profile: &ColorProfile) -> Option<Arc<Transform8BitExecutor>> {
    if profile.color_space != DataColorSpace::Rgb {
        return None;
    }
    let (srgb, options) = (ColorProfile::new_srgb(), TransformOptions::default());
    let transform = profile.create_transform_8bit(Layout::Rgba, &srgb, Layout::Rgba, options);
    transform.ok()
}

fn convert(rgba: &mut [u8], width: usize, transform: &Transform8BitExecutor) {
    let mut row = vec![0; width * 4];
    for pixels in rgba.chunks_exact_mut(width * 4) {
        if transform.transform(pixels, &mut row).is_ok() {
            pixels.copy_from_slice(&row);
        }
    }
}
