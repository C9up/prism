//! Writing the result back out.

use image::codecs::avif::AvifEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::{DynamicImage, ImageFormat};
use std::borrow::Cow;
use std::io::Cursor;

use crate::error::EngineError;

/// Encode, dropping every piece of metadata the input carried.
///
/// Not a step that has to be taken: these encoders write pixels, so EXIF,
/// GPS, XMP and colour profiles simply do not survive. Worth stating because
/// it is a privacy property people expect to have to ask for.
///
/// Three formats take a hand-written path because they need a decision the
/// generic one cannot make — a quality, a lossless mode, an alpha channel the
/// container cannot hold. Everything else goes through `image`'s own
/// `write_to`, which is also what keeps a newly-enabled format working here
/// without a matching arm being added.
pub fn encode(
    image: &DynamicImage,
    format: ImageFormat,
    quality: u8,
    depth: u8,
) -> Result<Vec<u8>, EngineError> {
    encode_with_effort(image, format, quality, depth, DEFAULT_EFFORT)
}

/// CPU effort when none is asked for: 0 is fastest, 9 slowest — sharp's
/// scale and sharp's default.
pub const DEFAULT_EFFORT: u8 = 4;

/// Highest effort accepted.
pub const MAX_EFFORT: u8 = 9;

/// [`encode`], with the CPU effort an AVIF is encoded at.
///
/// AVIF is the one format here whose encoder trades minutes of CPU for bytes,
/// so it is the one that takes the knob. Effort is sharp's 0 (fastest) to 9
/// (slowest); `image`'s AVIF encoder counts speed the other way, 10 (fastest)
/// to 1, so `speed = 10 - effort`.
pub fn encode_with_effort(
    image: &DynamicImage,
    format: ImageFormat,
    quality: u8,
    depth: u8,
    effort: u8,
) -> Result<Vec<u8>, EngineError> {
    let mut out = Vec::new();
    match format {
        ImageFormat::Jpeg => {
            // JPEG has no alpha, and `to_rgb8()` alone does NOT solve that:
            // it drops the alpha channel and keeps whatever colour was
            // underneath, so a fully transparent red pixel is written as
            // opaque red. The image has to be composited onto a background
            // first — see `flatten` in lib.rs.
            out = encode_jpeg(&as_rgb8(image), quality.clamp(1, 100))
                .map_err(|error| EngineError::Encode(error.to_string()))?;
        }
        ImageFormat::Png => {
            // PNG is one of the two formats that carries sixteen bits, so a
            // pipeline asking for depth gets it here rather than being
            // silently narrowed.
            let source = if depth >= 16 {
                Cow::Owned(DynamicImage::ImageRgba16(image.to_rgba16()))
            } else {
                Cow::Borrowed(image)
            };
            let mut cursor = Cursor::new(&mut out);
            source
                .write_with_encoder(PngEncoder::new(&mut cursor))
                .map_err(|error| EngineError::Encode(error.to_string()))?;
        }
        ImageFormat::WebP => {
            let rgba = as_rgba8(image);
            if quality >= 100 {
                // Lossless, through `image`'s own encoder. Asked for
                // explicitly by a quality of 100 — the one value that cannot
                // mean "compress a bit".
                let mut cursor = Cursor::new(&mut out);
                rgba.write_with_encoder(WebPEncoder::new_lossless(&mut cursor))
                    .map_err(|error| EngineError::Encode(error.to_string()))?;
            } else {
                // Lossy, through libwebp. `image` has no lossy WebP encoder,
                // and a lossless WebP is several times the size of a lossy
                // one — which defeats the reason anyone reaches for the
                // format at all. libwebp is vendored and built from source by
                // `libwebp-sys`, so this costs a C compiler at build time and
                // no system library.
                let encoder =
                    webp::Encoder::from_rgba(rgba.as_bytes(), rgba.width(), rgba.height());
                out = encoder.encode(f32::from(quality.clamp(1, 100))).to_vec();
            }
        }
        ImageFormat::Avif => {
            // Not the generic path: `write_to` builds `AvifEncoder::new`,
            // which is speed 4 and quality 80 whatever was asked — the
            // quality never reached the encoder.
            let speed = 10 - effort.min(MAX_EFFORT);
            let mut cursor = Cursor::new(&mut out);
            as_rgba8(image)
                .write_with_encoder(AvifEncoder::new_with_speed_quality(
                    &mut cursor,
                    speed,
                    quality.clamp(1, 100),
                ))
                .map_err(|error| EngineError::Encode(error.to_string()))?;
        }
        other => {
            // The generic path. Several of these accept only one colour type —
            // Farbfeld wants 16-bit RGBA, HDR and OpenEXR want 32-bit float —
            // and `write_to` says so rather than writing something wrong, so
            // the conversion is attempted once and the refusal is reported as
            // it comes.
            let mut cursor = Cursor::new(&mut out);
            let converted = match other {
                ImageFormat::Farbfeld => DynamicImage::ImageRgba16(image.to_rgba16()),
                ImageFormat::Hdr | ImageFormat::OpenExr => {
                    DynamicImage::ImageRgb32F(image.to_rgb32f())
                }
                // TIFF is the other format that carries sixteen bits.
                ImageFormat::Tiff if depth >= 16 => DynamicImage::ImageRgba16(image.to_rgba16()),
                // GIF is palette-based but its encoder quantises for us; ICO
                // and the rest take 8-bit RGBA.
                _ => DynamicImage::ImageRgba8(image.to_rgba8()),
            };
            converted
                .write_to(&mut cursor, other)
                .map_err(|error| EngineError::Encode(error.to_string()))?;
        }
    }
    Ok(out)
}

/// An 8-bit RGB image as a baseline JPEG, through libjpeg-turbo.
///
/// Colour is kept at full resolution (4:4:4): halving it makes a smaller file
/// and smears coloured edges, text above all. The Huffman tables are computed
/// for the image, sharp's default: about 15% smaller at quality 82, still
/// twice as fast as `image`'s encoder, which writes the standard ones.
fn encode_jpeg(rgb: &DynamicImage, quality: u8) -> Result<Vec<u8>, turbojpeg::Error> {
    let (width, height) = (rgb.width() as usize, rgb.height() as usize);
    let mut compressor = turbojpeg::Compressor::new()?;
    compressor.set_quality(i32::from(quality))?;
    compressor.set_subsamp(turbojpeg::Subsamp::None)?;
    compressor.set_optimize(true)?;
    compressor.compress_to_vec(turbojpeg::Image {
        pixels: rgb.as_bytes(),
        width,
        pitch: width * 3,
        height,
        format: turbojpeg::PixelFormat::RGB,
    })
}

/// `image` as 8-bit RGB, borrowed when it is that already.
fn as_rgb8(image: &DynamicImage) -> Cow<'_, DynamicImage> {
    match image {
        DynamicImage::ImageRgb8(_) => Cow::Borrowed(image),
        _ => Cow::Owned(DynamicImage::ImageRgb8(image.to_rgb8())),
    }
}

/// `image` as 8-bit RGBA, borrowed when it is that already.
fn as_rgba8(image: &DynamicImage) -> Cow<'_, DynamicImage> {
    match image {
        DynamicImage::ImageRgba8(_) => Cow::Borrowed(image),
        _ => Cow::Owned(DynamicImage::ImageRgba8(image.to_rgba8())),
    }
}

/// What encoding `image` as `format` adds to it in memory, in bytes.
///
/// The converted copy each path builds (RGB for JPEG, 8-bit RGBA for WebP and
/// AVIF, 16-bit for a deep PNG or TIFF, float for HDR and OpenEXR), and as
/// much again for the encoder's own state and output — twice as much for the
/// lossy WebP and AVIF encoders, which build their YUV planes beside it, and
/// for JPEG, which holds every coefficient on 16 bits before writing. An
/// estimate, for [`crate::ops::charge`]; compressed output is smaller.
pub fn working_bytes(image: &DynamicImage, format: ImageFormat, depth: u8) -> u64 {
    let pixels = u64::from(image.width()) * u64::from(image.height());
    let (converted, factor) = match format {
        ImageFormat::Jpeg => (3, 4),
        ImageFormat::Png if depth >= 16 => (8, 2),
        // The image is read as it is.
        ImageFormat::Png => (u64::from(image.color().bytes_per_pixel()), 2),
        ImageFormat::WebP | ImageFormat::Avif => (4, 3),
        ImageFormat::Farbfeld => (8, 2),
        ImageFormat::Tiff if depth >= 16 => (8, 2),
        ImageFormat::Hdr | ImageFormat::OpenExr => (12, 2),
        _ => (4, 2),
    };
    pixels.saturating_mul(converted * factor)
}

/// Whether an output format can carry transparency.
///
/// JPEG cannot, and the float formats model light rather than coverage — an
/// alpha channel written there is not what a viewer will read back.
pub fn keeps_alpha(format: ImageFormat) -> bool {
    !matches!(
        format,
        ImageFormat::Jpeg | ImageFormat::Hdr | ImageFormat::OpenExr
    )
}
