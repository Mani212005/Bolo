//! Bolo's inner loops over vectors and pixels. Debug and test builds compile this
//! crate with full optimisation (`[profile.dev.package.kernels]` in the root
//! `Cargo.toml`), so the tests that use it do not run at debug speed.
//!
//! `image`'s own functions are generic, so the crate that calls them compiles
//! them: calling them from here is what makes them fast. `inline(never)` keeps
//! each loop in this crate.

use image::imageops::{self, FilterType};
use image::RgbImage;

/// Cosine of two unit vectors (their dot product); 0 for empty or mismatched ones.
#[inline(never)]
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[inline(never)]
pub fn crop(img: &RgbImage, x: u32, y: u32, w: u32, h: u32) -> RgbImage {
    imageops::crop_imm(img, x, y, w, h).to_image()
}

/// Copies `top` onto `bottom` with its top-left corner at (`x`, `y`).
#[inline(never)]
pub fn replace(bottom: &mut RgbImage, top: &RgbImage, x: i64, y: i64) {
    imageops::replace(bottom, top, x, y);
}

#[inline(never)]
pub fn resize_lanczos3(img: &RgbImage, w: u32, h: u32) -> RgbImage {
    imageops::resize(img, w, h, FilterType::Lanczos3)
}

#[inline(never)]
pub fn thumbnail(img: &RgbImage, w: u32, h: u32) -> RgbImage {
    imageops::thumbnail(img, w, h)
}
