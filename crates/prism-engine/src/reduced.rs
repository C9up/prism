//! Decoding a JPEG straight to a smaller size, when a resize comes next.
//!
//! A JPEG stores 8x8 blocks of frequencies. Computing only the low ones gives
//! the image at 1/2 or 1/4 of its size, already averaged: a thumbnail of a
//! photo then skips most of the inverse transform, and the resize after it
//! reads up to 16 times fewer pixels.
//!
//! This is a shortcut, never the authority: whatever it does not handle, or
//! reads as damaged, returns `None` and goes through the ordinary decoder,
//! which reports the error or tolerates the file as it always did. The probe
//! has already held the FULL dimensions to the limits.

use image::{ColorType, DynamicImage, GrayImage, RgbImage};
use jpeg_decoder::{Decoder, PixelFormat};

use crate::exif::{self, Orientation};
use crate::ops::{self, Plan};
use crate::{Limits, Operation};

/// How many times the target size the decoded image keeps, at least.
///
/// The final resize needs pixels to filter: without this margin the block
/// averages would be most of the result, which is visibly softer.
const MARGIN: f64 = 2.0;

/// The sizes tried, in eighths, smallest first. Not 1/8: on photos it strays
/// from the full decode by 36 to 47 dB where 1/4 keeps 43 to 55, for a few
/// milliseconds less.
const SCALES: [u32; 2] = [2, 4];

/// Scans past which the file is left to the ordinary decoder, which caps
/// them. `jpeg_decoder` does not, and each one walks the whole image.
/// Progressive encoders write about ten.
const MAX_SCANS: usize = 20;

/// `bytes` decoded, oriented, and with `operation` applied; `None` when the
/// ordinary path must do it.
pub(crate) fn decode(
    bytes: &[u8],
    (width, height): (u32, u32),
    colour: ColorType,
    operation: &Operation,
    limits: Limits,
    auto_orient: bool,
) -> Option<DynamicImage> {
    let orientation = if auto_orient {
        exif::orientation(bytes)
    } else {
        Orientation::Normal
    };
    let swaps = orientation.swaps_axes();
    let swap = |(w, h): (u32, u32)| if swaps { (h, w) } else { (w, h) };

    // Planned on the full size, so the result has the dimensions it would
    // have had: the reduced ones are rounded.
    let plan = plan(operation, swap((width, height)))?;
    let (scaled_width, scaled_height) = swap(plan.scaled);
    let eighths = SCALES.into_iter().find(|eighths| {
        let kept = |full: u32, target: u32| {
            f64::from(full) * f64::from(*eighths) / 8.0 >= f64::from(target) * MARGIN
        };
        kept(width, scaled_width) && kept(height, scaled_height)
    })?;
    let scans = bytes
        .windows(2)
        .filter(|pair| *pair == [0xFF, 0xDA])
        .count();
    if scans > MAX_SCANS || untransformed(bytes) {
        return None;
    }

    let image = decode_eighths(bytes, (width, height), colour, eighths)?;
    // The last column and row can stand for less than a whole block.
    let area = [width, height].map(|full| f64::from(full) * f64::from(eighths) / 8.0);
    let image = plan
        .scale(&image, (scaled_width, scaled_height), area, limits)
        .ok()?;
    Some(plan.crop(ops::apply_orientation(image, orientation)))
}

/// Whether an Adobe marker says the samples are not YCbCr. The two decoders
/// disagree on such a file when it also carries a JFIF marker.
fn untransformed(bytes: &[u8]) -> bool {
    const YCBCR: u8 = 1;
    // Marker, length, "Adobe", version, two flags, then the transform.
    bytes.windows(16).any(|segment| {
        segment.starts_with(&[0xFF, 0xEE]) && &segment[4..9] == b"Adobe" && segment[15] != YCBCR
    })
}

fn plan(operation: &Operation, full: (u32, u32)) -> Option<Plan> {
    match operation {
        Operation::Resize { width, height, fit } => {
            Plan::resize(full, *width, *height, *fit).ok()?
        }
        Operation::Thumbnail {
            width,
            height,
            exact,
        } => Plan::thumbnail(full, *width, *height, *exact).ok(),
        _ => None,
    }
}

/// `bytes` at `eighths`/8 of its size, for the two layouts whose colours need
/// no profile to read: grey and RGB.
fn decode_eighths(
    bytes: &[u8],
    (width, height): (u32, u32),
    colour: ColorType,
    eighths: u32,
) -> Option<DynamicImage> {
    let side = |full: u32| (full * eighths).div_ceil(8);
    let (width, height) = (side(width), side(height));
    let requested = (u16::try_from(width).ok()?, u16::try_from(height).ok()?);

    // Left alone, `jpeg_decoder` spreads over every core; `concurrency` says
    // how many a `Prism` may use.
    let one_thread = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .ok()?;
    let (format, samples) = one_thread.install(|| {
        let mut decoder = Decoder::new(bytes);
        if decoder.scale(requested.0, requested.1).ok()? != requested {
            return None;
        }
        let format = decoder.info()?.pixel_format;
        Some((format, decoder.decode().ok()?))
    })?;
    match (format, colour) {
        (PixelFormat::RGB24, ColorType::Rgb8) => {
            RgbImage::from_raw(width, height, samples).map(DynamicImage::ImageRgb8)
        }
        (PixelFormat::L8, ColorType::L8) => {
            GrayImage::from_raw(width, height, samples).map(DynamicImage::ImageLuma8)
        }
        _ => None,
    }
}
