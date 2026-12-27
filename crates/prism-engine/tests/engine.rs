//! Engine tests.
//!
//! Fixtures are built in-process rather than checked in: a PNG generated here
//! cannot drift from the decoder that reads it, and the one file that must be
//! hand-made — a header lying about its size — is clearer written out byte by
//! byte than committed as an opaque blob.

use image::{ImageFormat, Rgba, RgbaImage};
use prism_engine::{encode, guard, inspect, ops::Fit, process, Limits, Operation, Output};

/// A solid image, encoded.
fn fixture(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
    let mut image = RgbaImage::new(width, height);
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        *pixel = Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
    }
    encode::encode(&image::DynamicImage::ImageRgba8(image), format, 90, 8).expect("fixture encodes")
}

fn output(format: ImageFormat) -> Output {
    Output {
        format,
        quality: 82,
        background: Output::WHITE,
        depth: Output::DEPTH_8,
        effort: encode::DEFAULT_EFFORT,
    }
}

/// A VALID PNG whose header declares `width` x `height` and whose body is a
/// few bytes.
///
/// This is the decompression bomb in its smallest form: a file the decoder
/// accepts, that asks it to allocate the product of two numbers it was
/// handed. It has to be a well-formed stream — a truncated one is refused as
/// unreadable long before the dimensions are consulted, which would test the
/// wrong thing.
fn lying_png(width: u32, height: u32) -> Vec<u8> {
    fn crc(bytes: &[u8]) -> u32 {
        let mut table = [0u32; 256];
        for (i, entry) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *entry = c;
        }
        let mut c = 0xFFFF_FFFFu32;
        for byte in bytes {
            c = table[((c ^ u32::from(*byte)) & 0xFF) as usize] ^ (c >> 8);
        }
        c ^ 0xFFFF_FFFF
    }

    fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
        let mut body = kind.to_vec();
        body.extend_from_slice(payload);
        png.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        png.extend_from_slice(&body);
        png.extend_from_slice(&crc(&body).to_be_bytes());
    }

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA, no interlace
    chunk(&mut png, b"IHDR", &ihdr);
    // An empty deflate stream. Never decompressed by a dimension read — which
    // is the entire reason the guard can refuse before allocating.
    chunk(
        &mut png,
        b"IDAT",
        &[0x78, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
    );
    chunk(&mut png, b"IEND", &[]);
    png
}

#[test]
fn identifies_the_format_from_the_content() {
    let png = fixture(8, 8, ImageFormat::Png);
    let meta = inspect(&png, Limits::default()).expect("inspects");
    assert_eq!(meta.format, "png");
    assert_eq!((meta.width, meta.height), (8, 8));

    let jpeg = fixture(8, 8, ImageFormat::Jpeg);
    assert_eq!(
        inspect(&jpeg, Limits::default()).expect("inspects").format,
        "jpeg"
    );
}

#[test]
fn refuses_a_header_that_declares_more_pixels_than_allowed() {
    // The whole point: this must fail on the HEADER, before anything asks the
    // allocator for 2.5 billion pixels.
    let bomb = lying_png(50_000, 50_000);
    assert!(bomb.len() < 100, "the bomb is tiny — that is the attack");
    let error = inspect(&bomb, Limits::default()).expect_err("refuses");
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
}

#[test]
fn pixel_count_does_not_overflow_into_a_small_number() {
    // 65536 x 65536 overflows u32 to exactly 0. Multiplied in u32 the guard
    // would compare 0 against the limit and wave through the largest image
    // expressible.
    let bomb = lying_png(65_536, 65_536);
    assert_eq!(
        inspect(&bomb, Limits::default())
            .expect_err("refuses")
            .code(),
        "TOO_MANY_PIXELS"
    );
}

#[test]
fn refuses_an_input_over_the_byte_limit() {
    let png = fixture(64, 64, ImageFormat::Png);
    let limits = Limits {
        max_bytes: 10,
        ..Limits::default()
    };
    assert_eq!(
        inspect(&png, limits).expect_err("refuses").code(),
        "INPUT_TOO_LARGE"
    );
}

#[test]
fn refuses_bytes_that_are_not_an_image() {
    assert_eq!(
        inspect(
            b"<svg xmlns='http://www.w3.org/2000/svg'></svg>",
            Limits::default()
        )
        .expect_err("refuses")
        .code(),
        "UNKNOWN_FORMAT"
    );
    assert_eq!(
        inspect(b"", Limits::default()).expect_err("refuses").code(),
        "EMPTY_INPUT"
    );
}

/// A real, decodable GIF.
fn fixture_gif() -> Vec<u8> {
    let mut image = RgbaImage::new(2, 2);
    for pixel in image.pixels_mut() {
        *pixel = Rgba([10, 200, 30, 255]);
    }
    encode::encode(
        &image::DynamicImage::ImageRgba8(image),
        ImageFormat::Gif,
        90,
        8,
    )
    .expect("gif encodes")
}

#[test]
fn refuses_a_format_outside_the_allowlist() {
    // A GIF is a perfectly valid image, its decoder IS compiled in, and it is
    // still refused by default: accepting thirteen more parsers from an upload
    // form is a decision, not a default.
    let gif = fixture_gif();
    let error = inspect(&gif, Limits::default()).expect_err("refuses");
    assert_eq!(error.code(), "FORMAT_NOT_ALLOWED");
    // The message must name what IS accepted, or it is not actionable.
    assert!(format!("{error}").contains("jpeg"), "got {error}");
}

#[test]
fn an_application_can_widen_the_allowlist() {
    let limits = Limits {
        allowed: guard::FormatSet::from_names(["jpeg", "png", "webp", "gif"]).expect("names"),
        ..Limits::default()
    };
    assert_eq!(
        inspect(&fixture_gif(), limits).expect("accepts").format,
        "gif"
    );
}

#[test]
fn widening_to_everything_is_possible_and_explicit() {
    let limits = Limits {
        allowed: guard::FormatSet::all(),
        ..Limits::default()
    };
    assert_eq!(
        inspect(&fixture_gif(), limits).expect("accepts").format,
        "gif"
    );
}

#[test]
fn an_unknown_name_in_the_allowlist_is_refused_rather_than_ignored() {
    // Silently dropping a typo'd name would narrow the allowlist without
    // saying so, and the failure would surface as an upload rejected in
    // production for no visible reason.
    assert_eq!(
        guard::FormatSet::from_names(["jpeg", "jpeg2000"])
            .expect_err("refuses")
            .code(),
        "UNSUPPORTED_FORMAT"
    );
}

#[test]
fn resize_keeps_the_aspect_ratio_when_one_side_is_given() {
    let png = fixture(1000, 500, ImageFormat::Png);
    let out = process(
        &png,
        &[Operation::Resize {
            width: Some(300),
            height: None,
            fit: Fit::Contain,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("resizes");
    let meta = inspect(&out, Limits::default()).expect("inspects");
    assert_eq!((meta.width, meta.height), (300, 150));
}

#[test]
fn cover_fills_the_box_exactly_and_contain_does_not() {
    let png = fixture(1000, 500, ImageFormat::Png);
    let cover = process(
        &png,
        &[Operation::Resize {
            width: Some(200),
            height: Some(200),
            fit: Fit::Cover,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("covers");
    let meta = inspect(&cover, Limits::default()).expect("inspects");
    assert_eq!((meta.width, meta.height), (200, 200));

    let contain = process(
        &png,
        &[Operation::Resize {
            width: Some(200),
            height: Some(200),
            fit: Fit::Contain,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("contains");
    let meta = inspect(&contain, Limits::default()).expect("inspects");
    assert_eq!((meta.width, meta.height), (200, 100));
}

#[test]
fn inside_never_enlarges() {
    let png = fixture(50, 40, ImageFormat::Png);
    let out = process(
        &png,
        &[Operation::Resize {
            width: Some(4000),
            height: Some(4000),
            fit: Fit::Inside,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("leaves it alone");
    let meta = inspect(&out, Limits::default()).expect("inspects");
    assert_eq!((meta.width, meta.height), (50, 40));
}

#[test]
fn a_crop_outside_the_image_is_refused_rather_than_clamped() {
    // `crop_imm` clamps silently, which returns a smaller picture than asked
    // for with nothing to say so.
    let png = fixture(100, 100, ImageFormat::Png);
    let error = process(
        &png,
        &[Operation::Crop {
            x: 80,
            y: 80,
            width: 50,
            height: 50,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect_err("refuses");
    assert_eq!(error.code(), "INVALID_GEOMETRY");
}

#[test]
fn rotation_normalises_and_swaps_the_axes() {
    let png = fixture(100, 50, ImageFormat::Png);
    for degrees in [90, 450, -270] {
        let out = process(
            &png,
            &[Operation::Rotate(degrees)],
            &output(ImageFormat::Png),
            Limits::default(),
            true,
        )
        .expect("rotates");
        let meta = inspect(&out, Limits::default()).expect("inspects");
        assert_eq!((meta.width, meta.height), (50, 100), "at {degrees}");
    }
}

#[test]
fn a_rotation_that_is_not_a_right_angle_is_refused() {
    let png = fixture(10, 10, ImageFormat::Png);
    assert_eq!(
        process(
            &png,
            &[Operation::Rotate(45)],
            &output(ImageFormat::Png),
            Limits::default(),
            true,
        )
        .expect_err("refuses")
        .code(),
        "INVALID_GEOMETRY"
    );
}

#[test]
fn a_transparent_png_becomes_white_not_black_as_jpeg() {
    // Converting an RGBA canvas straight to JPEG leaves the alpha channel
    // behind and the transparent area reads as black.
    let mut image = RgbaImage::new(4, 4);
    for pixel in image.pixels_mut() {
        *pixel = Rgba([255, 0, 0, 0]); // fully transparent
    }
    let png = encode::encode(
        &image::DynamicImage::ImageRgba8(image),
        ImageFormat::Png,
        90,
        8,
    )
    .expect("png");

    let jpeg = process(
        &png,
        &[],
        &output(ImageFormat::Jpeg),
        Limits::default(),
        true,
    )
    .expect("converts");
    let decoded = image::load_from_memory(&jpeg).expect("decodes").to_rgb8();
    let pixel = decoded.get_pixel(0, 0);
    assert!(
        pixel.0.iter().all(|channel| *channel > 200),
        "expected near-white, got {pixel:?}"
    );
}

#[test]
fn metadata_never_survives_a_pass_through_the_engine() {
    // Not an implementation detail to rely on loosely: a holiday photo
    // carries the house's coordinates, and re-encoding from pixels is what
    // drops them.
    let jpeg = fixture(16, 16, ImageFormat::Jpeg);
    let out = process(
        &jpeg,
        &[],
        &output(ImageFormat::Jpeg),
        Limits::default(),
        true,
    )
    .expect("re-encodes");
    let mut cursor = std::io::Cursor::new(&out);
    assert!(
        exif::Reader::new()
            .read_from_container(&mut cursor)
            .is_err(),
        "the output still carries an EXIF block"
    );
}

#[test]
fn an_overlay_is_guarded_exactly_like_the_input() {
    let base = fixture(100, 100, ImageFormat::Png);
    let error = process(
        &base,
        &[Operation::Composite {
            image: lying_png(60_000, 60_000),
            x: 0,
            y: 0,
            opacity: 1.0,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect_err("refuses");
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
}

#[test]
fn the_output_format_is_what_was_asked_for() {
    let png = fixture(20, 20, ImageFormat::Png);
    for (format, name) in [
        (ImageFormat::Jpeg, "jpeg"),
        (ImageFormat::Png, "png"),
        (ImageFormat::WebP, "webp"),
    ] {
        let out = process(&png, &[], &output(format), Limits::default(), true).expect("encodes");
        assert_eq!(
            inspect(&out, Limits::default()).expect("inspects").format,
            name
        );
    }
}

#[test]
fn an_unknown_output_format_is_refused_by_name() {
    assert_eq!(
        guard::parse_format("jpeg2000").expect_err("refuses").code(),
        "UNSUPPORTED_FORMAT"
    );
    assert!(guard::parse_format("JPG").is_ok(), "case-insensitive");
    assert!(guard::parse_format("avif").is_ok(), "avif encodes");
}

#[test]
fn a_format_that_reads_but_cannot_be_written_is_refused_up_front() {
    // `image` has no DDS encoder. Saying so here beats failing inside the
    // encoder with a message about a trait bound.
    let error = guard::parse_format("dds").expect_err("refuses");
    assert_eq!(error.code(), "UNSUPPORTED_FORMAT");
    assert!(format!("{error}").contains("not written"), "got {error}");
}

// ─── Filters ────────────────────────────────────────────────────────

/// Run one operation and hand back the decoded pixels.
fn run_one(op: Operation) -> image::RgbaImage {
    let png = fixture(32, 32, ImageFormat::Png);
    let out = process(
        &png,
        &[op],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("runs");
    image::load_from_memory(&out).expect("decodes").to_rgba8()
}

fn baseline() -> image::RgbaImage {
    let png = fixture(32, 32, ImageFormat::Png);
    image::load_from_memory(&png).expect("decodes").to_rgba8()
}

#[test]
fn every_filter_actually_changes_the_pixels() {
    // A forwarding bug that silently returned the input would pass any
    // dimension assertion; comparing against the untouched image is what
    // catches it.
    let before = baseline();
    for (name, op) in [
        ("blur", Operation::Blur(2.0)),
        ("fastBlur", Operation::FastBlur(2.0)),
        (
            "sharpen",
            Operation::Sharpen {
                sigma: 2.0,
                threshold: 0,
            },
        ),
        ("brighten", Operation::Brighten(40)),
        ("contrast", Operation::Contrast(40.0)),
        ("hueRotate", Operation::HueRotate(90)),
        ("invert", Operation::Invert),
        ("grayscale", Operation::Grayscale),
        (
            "filter3x3",
            Operation::Filter3x3(vec![0.0, -1.0, 0.0, -1.0, 5.0, -1.0, 0.0, -1.0, 0.0]),
        ),
    ] {
        assert_ne!(run_one(op).into_raw(), before.clone().into_raw(), "{name}");
    }
}

#[test]
fn grayscale_leaves_no_colour_behind() {
    for pixel in run_one(Operation::Grayscale).pixels() {
        assert_eq!(pixel.0[0], pixel.0[1], "r == g");
        assert_eq!(pixel.0[1], pixel.0[2], "g == b");
    }
}

#[test]
fn invert_is_its_own_inverse() {
    let png = fixture(16, 16, ImageFormat::Png);
    let once = process(
        &png,
        &[Operation::Invert, Operation::Invert],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("runs");
    let back = image::load_from_memory(&once).expect("decodes").to_rgba8();
    let original = image::load_from_memory(&png).expect("decodes").to_rgba8();
    assert_eq!(back.into_raw(), original.into_raw());
}

#[test]
fn an_unbounded_blur_is_refused_rather_than_run() {
    // The cost of a Gaussian grows with its radius, on a buffer the caller
    // also sized. An unbounded sigma is a denial of service, not a blurry
    // picture.
    for sigma in [-1.0, 1000.0, f32::INFINITY, f32::NAN] {
        assert_eq!(
            process(
                &fixture(8, 8, ImageFormat::Png),
                &[Operation::Blur(sigma)],
                &output(ImageFormat::Png),
                Limits::default(),
                true,
            )
            .expect_err("refuses")
            .code(),
            "INVALID_GEOMETRY",
            "for sigma {sigma}"
        );
    }
}

#[test]
fn a_sigma_image_would_assert_on_is_refused_before_it_reaches_image() {
    // `image` asserts a Gaussian sigma is normal: a subnormal one panicked
    // inside it, and so does an unsharp mask of radius zero.
    let subnormal = f32::from_bits(1);
    let refusals = [
        Operation::Blur(subnormal),
        Operation::FastBlur(subnormal),
        Operation::Sharpen {
            sigma: subnormal,
            threshold: 0,
        },
        Operation::Sharpen {
            sigma: 0.0,
            threshold: 0,
        },
    ];
    for op in refusals {
        let label = format!("{op:?}");
        assert_eq!(
            process(
                &fixture(8, 8, ImageFormat::Png),
                &[op],
                &output(ImageFormat::Png),
                Limits::default(),
                true,
            )
            .expect_err(&label)
            .code(),
            "INVALID_GEOMETRY",
            "for {label}"
        );
    }
    // Zero is still a blur: `image` reads it as its own default radius.
    process(
        &fixture(8, 8, ImageFormat::Png),
        &[Operation::Blur(0.0)],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("a zero blur runs");
}

#[test]
fn a_composite_opacity_that_is_not_in_zero_to_one_is_refused() {
    let overlay = fixture(2, 2, ImageFormat::Png);
    for opacity in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
        assert_eq!(
            process(
                &fixture(8, 8, ImageFormat::Png),
                &[Operation::Composite {
                    image: overlay.clone(),
                    x: 0,
                    y: 0,
                    opacity,
                }],
                &output(ImageFormat::Png),
                Limits::default(),
                true,
            )
            .expect_err("refuses")
            .code(),
            "INVALID_GEOMETRY",
            "for opacity {opacity}"
        );
    }
}

#[test]
fn brightness_and_contrast_are_bounded() {
    for op in [Operation::Brighten(9_000), Operation::Contrast(9_000.0)] {
        assert_eq!(
            process(
                &fixture(8, 8, ImageFormat::Png),
                &[op],
                &output(ImageFormat::Png),
                Limits::default(),
                true,
            )
            .expect_err("refuses")
            .code(),
            "INVALID_GEOMETRY"
        );
    }
}

#[test]
fn a_kernel_that_is_not_three_by_three_is_refused() {
    assert_eq!(
        process(
            &fixture(8, 8, ImageFormat::Png),
            &[Operation::Filter3x3(vec![1.0, 2.0, 3.0])],
            &output(ImageFormat::Png),
            Limits::default(),
            true,
        )
        .expect_err("refuses")
        .code(),
        "INVALID_GEOMETRY"
    );
}

#[test]
fn thumbnail_keeps_the_aspect_ratio_unless_told_otherwise() {
    let png = fixture(400, 200, ImageFormat::Png);
    let kept = process(
        &png,
        &[Operation::Thumbnail {
            width: Some(40),
            height: Some(40),
            exact: false,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("runs");
    let meta = inspect(&kept, Limits::default()).expect("inspects");
    assert_eq!((meta.width, meta.height), (40, 20));

    let exact = process(
        &png,
        &[Operation::Thumbnail {
            width: Some(40),
            height: Some(40),
            exact: true,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("runs");
    let meta = inspect(&exact, Limits::default()).expect("inspects");
    assert_eq!((meta.width, meta.height), (40, 40));
}

#[test]
fn a_hue_rotation_wraps_instead_of_being_refused() {
    // Unlike the bounded knobs, hue is circular: 400 degrees is 40.
    for degrees in [-720, 0, 400] {
        assert!(process(
            &fixture(8, 8, ImageFormat::Png),
            &[Operation::HueRotate(degrees)],
            &output(ImageFormat::Png),
            Limits::default(),
            true,
        )
        .is_ok());
    }
}

// ─── Colour spaces ──────────────────────────────────────────────────

#[test]
fn converting_between_named_spaces_changes_the_samples() {
    // sRGB and Display P3 have different primaries, so the same colour needs
    // different numbers in each. An implementation that reinterpreted the
    // samples instead of transforming them would leave them identical.
    let png = fixture(16, 16, ImageFormat::Png);
    let out = process(
        &png,
        &[Operation::ConvertColourSpace {
            to: "display-p3".into(),
            from: None,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("converts");
    let before = image::load_from_memory(&png).expect("decodes").to_rgba8();
    let after = image::load_from_memory(&out).expect("decodes").to_rgba8();
    assert_ne!(before.into_raw(), after.into_raw());
}

#[test]
fn converting_to_the_space_it_is_already_in_is_a_no_op() {
    let png = fixture(16, 16, ImageFormat::Png);
    let out = process(
        &png,
        &[Operation::ConvertColourSpace {
            to: "srgb".into(),
            from: None,
        }],
        &output(ImageFormat::Png),
        Limits::default(),
        true,
    )
    .expect("converts");
    let before = image::load_from_memory(&png).expect("decodes").to_rgba8();
    let after = image::load_from_memory(&out).expect("decodes").to_rgba8();
    assert_eq!(before.into_raw(), after.into_raw());
}

#[test]
fn declaring_the_source_changes_the_result() {
    // `from` overrides what the file claims. Converting to P3 from sRGB and
    // from Rec.2020 cannot land in the same place — if it did, `from` would
    // be decorative.
    let png = fixture(16, 16, ImageFormat::Png);
    let run = |from: Option<&str>| {
        process(
            &png,
            &[Operation::ConvertColourSpace {
                to: "display-p3".into(),
                from: from.map(str::to_string),
            }],
            &output(ImageFormat::Png),
            Limits::default(),
            true,
        )
        .expect("converts")
    };
    assert_ne!(run(None), run(Some("dci-p3")));
}

#[test]
fn every_named_space_round_trips_through_its_own_name() {
    for name in ["srgb", "linear-srgb", "display-p3", "dci-p3", "rec709"] {
        let cicp = prism_engine::colour::parse_space(name).expect(name);
        assert_eq!(prism_engine::colour::space_name(cicp), name, "{name}");
    }
}

#[test]
fn an_unknown_space_is_refused_and_says_what_it_knows() {
    // Adobe RGB is the one people ask for, and CICP has no code point for it.
    // Saying which names exist is the only useful answer.
    let error = prism_engine::colour::parse_space("adobe-rgb").expect_err("refuses");
    assert_eq!(error.code(), "COLOUR_SPACE");
    assert!(format!("{error}").contains("display-p3"), "got {error}");
}

#[test]
fn every_named_space_can_actually_be_converted_to() {
    // A name that only ever raises is worse than an absent one. This is what
    // caught rec2020 and the two HDR transfers: `image` has no colorimetric
    // interpretation for BT.2020 primaries, so they were removed rather than
    // shipped.
    let png = fixture(8, 8, ImageFormat::Png);
    for name in ["srgb", "linear-srgb", "display-p3", "dci-p3", "rec709"] {
        process(
            &png,
            &[Operation::ConvertColourSpace {
                to: name.into(),
                from: None,
            }],
            &output(ImageFormat::Png),
            Limits::default(),
            true,
        )
        .unwrap_or_else(|error| panic!("{name} must convert, got {error}"));
    }
}

#[test]
fn inspect_reports_a_colour_space() {
    let meta = inspect(&fixture(8, 8, ImageFormat::Png), Limits::default()).expect("inspects");
    // `srgb` for a file that declares nothing, which is most of them.
    assert_eq!(meta.colour_space, "srgb");
}

#[test]
fn sixteen_bits_survive_into_the_formats_that_carry_them() {
    let png = fixture(8, 8, ImageFormat::Png);
    let deep = Output {
        format: ImageFormat::Png,
        quality: 82,
        background: Output::WHITE,
        depth: Output::DEPTH_16,
        effort: encode::DEFAULT_EFFORT,
    };
    let out = process(&png, &[], &deep, Limits::default(), true).expect("encodes");
    let decoded = image::load_from_memory(&out).expect("decodes");
    // `color()` reports the sample type the file actually carries.
    assert!(
        format!("{:?}", decoded.color()).contains("16"),
        "expected a 16-bit colour type, got {:?}",
        decoded.color()
    );
}

#[test]
fn asking_for_sixteen_bits_from_a_format_that_cannot_is_not_an_error() {
    // JPEG is eight bits by definition. Narrowing quietly beats refusing: a
    // pipeline that sets depth once should not break when its output format
    // is switched.
    let png = fixture(8, 8, ImageFormat::Png);
    let deep = Output {
        format: ImageFormat::Jpeg,
        quality: 82,
        background: Output::WHITE,
        depth: Output::DEPTH_16,
        effort: encode::DEFAULT_EFFORT,
    };
    assert!(process(&png, &[], &deep, Limits::default(), true).is_ok());
}

#[test]
fn webp_is_lossy_by_default_and_lossless_on_request() {
    // The whole reason anyone reaches for WebP is size. A lossless-only
    // encoder produces files several times larger, which defeats it.
    let png = fixture(64, 64, ImageFormat::Png);
    let lossy = process(
        &png,
        &[],
        &Output {
            format: ImageFormat::WebP,
            quality: 60,
            background: Output::WHITE,
            depth: Output::DEPTH_8,
            effort: encode::DEFAULT_EFFORT,
        },
        Limits::default(),
        true,
    )
    .expect("lossy");
    let lossless = process(
        &png,
        &[],
        &Output {
            format: ImageFormat::WebP,
            quality: 100,
            background: Output::WHITE,
            depth: Output::DEPTH_8,
            effort: encode::DEFAULT_EFFORT,
        },
        Limits::default(),
        true,
    )
    .expect("lossless");

    assert!(
        lossy.len() < lossless.len(),
        "lossy {} should be smaller than lossless {}",
        lossy.len(),
        lossless.len()
    );
    // Both must still be WebP the reader recognises.
    for bytes in [&lossy, &lossless] {
        assert_eq!(
            inspect(bytes, Limits::default()).expect("inspects").format,
            "webp"
        );
    }
}

#[test]
fn webp_quality_actually_moves_the_size() {
    let png = fixture(64, 64, ImageFormat::Png);
    let at = |quality: u8| {
        process(
            &png,
            &[],
            &Output {
                format: ImageFormat::WebP,
                quality,
                background: Output::WHITE,
                depth: Output::DEPTH_8,
                effort: encode::DEFAULT_EFFORT,
            },
            Limits::default(),
            true,
        )
        .expect("encodes")
        .len()
    };
    assert!(at(20) < at(90), "{} should be under {}", at(20), at(90));
}

// ─── Output bounds ──────────────────────────────────────────────────
//
// The input is bounded by its header; what an operation BUILDS is bounded by
// the same ceiling. Rust aborts the process when an allocation fails — no
// panic, nothing `catch_unwind` sees — so each of these must be refused
// before `image` asks for the memory. Run without the bound, every one of
// them takes the test process down.

fn run(
    input: &[u8],
    operation: Operation,
    limits: Limits,
) -> Result<Vec<u8>, prism_engine::EngineError> {
    process(input, &[operation], &output(ImageFormat::Png), limits, true)
}

#[test]
fn refuses_a_resize_target_over_the_pixel_ceiling() {
    let png = fixture(4, 4, ImageFormat::Png);
    let error = run(
        &png,
        Operation::Resize {
            width: Some(100_000),
            height: Some(100_000),
            fit: Fit::Fill,
        },
        Limits::default(),
    )
    .expect_err("refuses");
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
}

#[test]
fn refuses_an_exact_thumbnail_over_the_pixel_ceiling() {
    let png = fixture(4, 4, ImageFormat::Png);
    let error = run(
        &png,
        Operation::Thumbnail {
            width: Some(100_000),
            height: Some(100_000),
            exact: true,
        },
        Limits::default(),
    )
    .expect_err("refuses");
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
}

#[test]
fn bounds_the_side_it_derives_from_the_aspect_ratio() {
    // Only a width is asked for — the endpoint's shape — and a 1x4000 strip
    // turns 60000 wide into 240 million tall.
    let png = fixture(1, 4000, ImageFormat::Png);
    for fit in [Fit::Contain, Fit::Cover, Fit::Fill] {
        let error = run(
            &png,
            Operation::Resize {
                width: Some(60_000),
                height: None,
                fit,
            },
            Limits::default(),
        )
        .expect_err("refuses");
        assert_eq!(error.code(), "TOO_MANY_PIXELS", "{fit:?}");
    }
}

#[test]
fn refuses_a_derived_side_past_u32_instead_of_wrapping_it() {
    let png = fixture(1, 4000, ImageFormat::Png);
    let error = run(
        &png,
        Operation::Resize {
            width: Some(u32::MAX),
            height: None,
            fit: Fit::Contain,
        },
        Limits::default(),
    )
    .expect_err("refuses");
    assert_eq!(error.code(), "INVALID_GEOMETRY");
}

#[test]
fn bounds_the_scaled_intermediate_of_a_cover_resize() {
    // The box is 16 MP, under the ceiling; covering it from a 1x4000 strip
    // first scales the strip to 4000 x 16 000 000.
    let png = fixture(1, 4000, ImageFormat::Png);
    let error = run(
        &png,
        Operation::Resize {
            width: Some(4000),
            height: Some(4000),
            fit: Fit::Cover,
        },
        Limits::default(),
    )
    .expect_err("refuses");
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
}

#[test]
fn bounds_the_vertical_pass_of_a_resample() {
    // The output is 20 000 pixels. The vertical pass in between is the
    // source width by the target height: 5000 x 20000, in 32-bit floats.
    let png = fixture(5000, 1, ImageFormat::Png);
    let error = run(
        &png,
        Operation::Resize {
            width: Some(1),
            height: Some(20_000),
            fit: Fit::Fill,
        },
        Limits {
            max_pixels: 50_000_000,
            ..Limits::default()
        },
    )
    .expect_err("refuses");
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
}

#[test]
fn a_resize_exactly_at_the_ceiling_succeeds() {
    let png = fixture(4, 4, ImageFormat::Png);
    let limits = Limits {
        max_pixels: 10_000,
        ..Limits::default()
    };
    let out = run(
        &png,
        Operation::Resize {
            width: Some(100),
            height: Some(100),
            fit: Fit::Fill,
        },
        limits,
    )
    .expect("at the ceiling is allowed");
    let meta = inspect(&out, limits).expect("inspects");
    assert_eq!((meta.width, meta.height), (100, 100));

    let error = run(
        &png,
        Operation::Resize {
            width: Some(100),
            height: Some(101),
            fit: Fit::Fill,
        },
        limits,
    )
    .expect_err("one row over is not");
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
}

#[test]
fn a_resize_inside_a_huge_box_that_changes_nothing_is_not_refused() {
    // `inside` never enlarges: a box far over the ceiling around a small
    // image allocates nothing, so there is nothing to refuse.
    let png = fixture(40, 30, ImageFormat::Png);
    let out = run(
        &png,
        Operation::Resize {
            width: Some(100_000),
            height: Some(100_000),
            fit: Fit::Inside,
        },
        Limits::default(),
    )
    .expect("unchanged");
    let meta = inspect(&out, Limits::default()).expect("inspects");
    assert_eq!((meta.width, meta.height), (40, 30));
}

const FONT: &[u8] = include_bytes!("../../../tests/fixtures/VellumTestSans.ttf");

fn watermark(text: String, size: f32) -> Operation {
    Operation::WatermarkText {
        text,
        font: FONT.to_vec(),
        size,
        colour: Output::WHITE,
        x: 0,
        y: 0,
    }
}

#[test]
fn refuses_a_watermark_layer_over_the_pixel_ceiling() {
    let png = fixture(4, 4, ImageFormat::Png);
    let error =
        run(&png, watermark("W".repeat(1000), 4096.0), Limits::default()).expect_err("refuses");
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
}

#[test]
fn refuses_a_watermark_text_over_the_length_limit() {
    let png = fixture(4, 4, ImageFormat::Png);
    let error = run(
        &png,
        watermark("W".repeat(20_000), 4096.0),
        Limits::default(),
    )
    .expect_err("refuses");
    assert_eq!(error.code(), "INVALID_GEOMETRY");
    assert!(error.to_string().contains("1024"), "{error}");
}

#[test]
fn a_watermark_at_the_length_limit_still_renders() {
    let png = fixture(64, 64, ImageFormat::Png);
    run(&png, watermark("i".repeat(1024), 8.0), Limits::default()).expect("renders");
}

// ─── AVIF ───────────────────────────────────────────────────────────

const AVIF_BOMB: &[u8] = include_bytes!("../../../tests/fixtures/declares-16000x16000.avif");

fn avif_limits() -> Limits {
    Limits {
        allowed: guard::FormatSet::from_names(["avif"]).expect("known"),
        ..Limits::default()
    }
}

#[test]
fn refuses_an_avif_bomb_from_its_headers_without_decoding_it() {
    // `image` decodes the whole frame to report an AVIF's size: 256 MP here,
    // a gigabyte, before the ceiling was consulted.
    let started = std::time::Instant::now();
    let error = inspect(AVIF_BOMB, avif_limits()).expect_err("refuses");
    let elapsed = started.elapsed();
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
    assert!(error.to_string().contains("256000000"), "{error}");
    assert!(
        elapsed < std::time::Duration::from_millis(50),
        "a header read, not a decode: {elapsed:?}"
    );

    let error = process(
        AVIF_BOMB,
        &[],
        &output(ImageFormat::Png),
        avif_limits(),
        true,
    )
    .expect_err("refuses");
    assert_eq!(error.code(), "TOO_MANY_PIXELS");
}

#[test]
fn reads_and_decodes_an_avif_within_the_ceiling() {
    let avif = fixture(48, 32, ImageFormat::Avif);
    let meta = inspect(&avif, avif_limits()).expect("inspects");
    assert_eq!(
        (meta.width, meta.height, meta.format.as_str()),
        (48, 32, "avif")
    );
    let png = process(&avif, &[], &output(ImageFormat::Png), avif_limits(), true).expect("decodes");
    let meta = inspect(&png, Limits::default()).expect("inspects");
    assert_eq!((meta.width, meta.height), (48, 32));
}

#[test]
fn refuses_an_avif_just_over_the_ceiling() {
    let avif = fixture(48, 32, ImageFormat::Avif);
    let limits = Limits {
        max_pixels: 48 * 32 - 1,
        ..avif_limits()
    };
    assert_eq!(
        inspect(&avif, limits).expect_err("refuses").code(),
        "TOO_MANY_PIXELS"
    );
}

#[test]
fn an_avif_that_is_not_one_is_unreadable_not_a_panic() {
    let mut avif = fixture(16, 16, ImageFormat::Avif);
    let length = avif.len();
    avif.truncate(length / 2);
    let error = inspect(&avif, avif_limits()).expect_err("refuses");
    assert_eq!(error.code(), "UNREADABLE");
}

#[test]
fn avif_honours_the_requested_quality() {
    // `write_to` used to pick speed 4 / quality 80 whatever was asked, so
    // every quality produced the same bytes.
    let png = fixture(96, 96, ImageFormat::Png);
    let at = |quality: u8| {
        process(
            &png,
            &[],
            &Output {
                quality,
                ..output(ImageFormat::Avif)
            },
            Limits::default(),
            true,
        )
        .expect("encodes")
    };
    let (low, high) = (at(10), at(90));
    assert!(
        low.len() < high.len(),
        "q10 {} bytes, q90 {} bytes",
        low.len(),
        high.len()
    );
}

#[test]
fn avif_effort_changes_the_encoding() {
    let png = fixture(96, 96, ImageFormat::Png);
    let at = |effort: u8| {
        process(
            &png,
            &[],
            &Output {
                effort,
                ..output(ImageFormat::Avif)
            },
            Limits::default(),
            true,
        )
        .expect("encodes")
    };
    let (fastest, default) = (at(0), at(encode::DEFAULT_EFFORT));
    assert_ne!(fastest, default, "effort reaches the encoder");
    let avif = Limits {
        allowed: guard::FormatSet::from_names(["avif"]).expect("known"),
        ..Limits::default()
    };
    let meta = inspect(&fastest, avif).expect("a valid AVIF");
    assert_eq!((meta.width, meta.height), (96, 96));
}

/// The component sampling factors a JPEG's baseline frame header declares.
fn jpeg_sampling(bytes: &[u8]) -> Vec<u8> {
    let at = bytes
        .windows(2)
        .position(|marker| marker == [0xff, 0xc0])
        .expect("a baseline frame header");
    let components = usize::from(bytes[at + 9]);
    (0..components)
        .map(|index| bytes[at + 11 + index * 3])
        .collect()
}

#[test]
fn a_jpeg_keeps_its_colour_at_full_resolution() {
    // One-pixel red and blue columns: halving the colour would average them.
    let stripes = image::RgbImage::from_fn(33, 17, |x, _| {
        image::Rgb(if x % 2 == 0 { [255, 0, 0] } else { [0, 0, 255] })
    });
    let source = image::DynamicImage::ImageRgb8(stripes);
    let jpeg = prism_engine::encode::encode(&source, ImageFormat::Jpeg, 95, 8).unwrap();
    assert_eq!(jpeg_sampling(&jpeg), [0x11, 0x11, 0x11]);

    let back = image::load_from_memory(&jpeg).unwrap().to_rgb8();
    assert_eq!(back.dimensions(), (33, 17));
    for (x, _, pixel) in back.enumerate_pixels() {
        let (strong, weak) = if x % 2 == 0 { (0, 2) } else { (2, 0) };
        assert!(pixel[strong] > 200 && pixel[weak] < 60, "{x}: {pixel:?}");
    }
}

#[test]
fn a_jpeg_too_wide_for_the_format_is_an_error() {
    let source = image::DynamicImage::new_rgb8(70_000, 1);
    assert!(prism_engine::encode::encode(&source, ImageFormat::Jpeg, 80, 8).is_err());
}

/// A photo-like gradient, `width` x `height`, as a JPEG.
fn jpeg_photo(width: u32, height: u32, grey: bool) -> Vec<u8> {
    let photo = image::RgbImage::from_fn(width, height, |x, y| {
        let wave = ((f64::from(x) / 37.0).sin() * (f64::from(y) / 23.0).cos() * 60.0) as i32;
        let red = 40 + (x * 160 / width) as i32 + wave;
        let green = 40 + (y * 160 / height) as i32 + wave;
        image::Rgb([red.clamp(0, 255) as u8, green.clamp(0, 255) as u8, 90])
    });
    let mut photo = image::DynamicImage::ImageRgb8(photo);
    if grey {
        photo = image::DynamicImage::ImageLuma8(photo.to_luma8());
    }
    let mut bytes = std::io::Cursor::new(Vec::new());
    photo.write_to(&mut bytes, ImageFormat::Jpeg).unwrap();
    bytes.into_inner()
}

/// `jpeg` with an EXIF block that says `orientation`.
fn with_orientation(jpeg: &[u8], orientation: u8) -> Vec<u8> {
    let mut exif = b"\xFF\xE1\x00\x22Exif\0\0MM\0\x2A\0\0\0\x08\0\x01".to_vec();
    exif.extend([
        0x01,
        0x12,
        0,
        3,
        0,
        0,
        0,
        1,
        0,
        orientation,
        0,
        0,
        0,
        0,
        0,
        0,
    ]);
    [&jpeg[..2], &exif, &jpeg[2..]].concat()
}

/// A JPEG about to be shrunk is decoded at a fraction of its size. A resize
/// that comes second is not, so a no-op first gives the ordinary path.
#[test]
fn a_reduced_jpeg_decode_gives_the_image_the_full_one_does() {
    let shrink = |width, height, fit| Operation::Resize { width, height, fit };
    let steps = [
        shrink(Some(100), None, Fit::Inside),
        shrink(None, Some(90), Fit::Contain),
        shrink(Some(120), Some(60), Fit::Fill),
        shrink(Some(97), Some(101), Fit::Cover),
        Operation::Thumbnail {
            width: Some(110),
            height: Some(110),
            exact: false,
        },
    ];
    for grey in [false, true] {
        // Sides that are not whole blocks at any scale.
        let photo = jpeg_photo(1003, 757, grey);
        for orientation in 1..=8 {
            let photo = with_orientation(&photo, orientation);
            for step in &steps {
                let run = |operations: &[Operation]| {
                    let bytes = process(
                        &photo,
                        operations,
                        &output(ImageFormat::Png),
                        Limits::default(),
                        true,
                    )
                    .unwrap();
                    image::load_from_memory(&bytes).unwrap()
                };
                let reduced = run(std::slice::from_ref(step));
                let full = run(&[Operation::Rotate(0), step.clone()]);
                let case = format!("grey {grey}, orientation {orientation}, {step:?}");
                assert_eq!(reduced.color(), full.color(), "{case}");
                let (reduced, full) = (reduced.to_rgb8(), full.to_rgb8());
                assert_eq!(reduced.dimensions(), full.dimensions(), "{case}");
                let total: u64 = reduced
                    .iter()
                    .zip(full.iter())
                    .map(|(a, b)| u64::from(a.abs_diff(*b)))
                    .sum();
                let mean = total as f64 / full.len() as f64;
                assert!(mean < 1.5, "{case}: samples differ by {mean} on average");
            }
        }
    }
}

/// The reduced decoder refuses what the ordinary one tolerates.
#[test]
fn a_truncated_jpeg_is_shrunk_as_it_was_before() {
    let photo = jpeg_photo(1003, 757, false);
    let half = &photo[..photo.len() / 2];
    let step = Operation::Resize {
        width: Some(100),
        height: None,
        fit: Fit::Inside,
    };
    let run = |operations: &[Operation]| {
        process(
            half,
            operations,
            &output(ImageFormat::Png),
            Limits::default(),
            true,
        )
        .unwrap()
    };
    assert_eq!(
        run(std::slice::from_ref(&step)),
        run(&[Operation::Rotate(0), step])
    );
}

/// Straight RGB samples under a JFIF header: the reduced decoder would read
/// them as YCbCr.
#[test]
fn an_adobe_jpeg_without_a_colour_transform_keeps_its_colours() {
    let photo = jpeg_photo(1003, 757, false);
    let adobe = b"\xFF\xEE\x00\x0EAdobe\0\x64\0\0\0\0\0";
    let photo = [&photo[..2], adobe, &photo[2..]].concat();
    let step = Operation::Resize {
        width: Some(100),
        height: None,
        fit: Fit::Inside,
    };
    let run = |operations: &[Operation]| {
        process(
            &photo,
            operations,
            &output(ImageFormat::Png),
            Limits::default(),
            true,
        )
        .unwrap()
    };
    assert_eq!(
        run(std::slice::from_ref(&step)),
        run(&[Operation::Rotate(0), step])
    );
}
