use image::{
    DynamicImage, ImageDecoder, ImageReader, Rgb, RgbImage, codecs::jpeg::JpegEncoder, imageops,
    metadata::Orientation,
};
use std::io::Cursor;

/// Target width for served/stored book covers (px). The output is always
/// exactly this wide, cropped or padded if the source aspect ratio is not 2:3.
pub const COVER_MAX_WIDTH: u32 = 300;

/// Target height for served/stored book covers (px). The output is always
/// exactly this tall, cropped or padded if the source aspect ratio is not 2:3.
pub const COVER_MAX_HEIGHT: u32 = 450;

/// Default JPEG quality for cover thumbnails (0-100).
pub const COVER_JPEG_QUALITY: u8 = 85;

/// Soft size cap for an encoded cover in bytes. If the first pass exceeds
/// this, we re-encode at a lower quality step before giving up.
pub const COVER_SIZE_CAP_BYTES: usize = 50 * 1024;

/// Hard cap on the raw input we accept. Prevents pathological files
/// from pinning memory during decode.
pub const COVER_MAX_INPUT_BYTES: usize = 10 * 1024 * 1024;

/// Largest relative gap between a source's aspect ratio and 2:3 for which the
/// cover is cropped to fill the frame instead of padded.
///
/// A real cover is rarely exact 2:3 (a mass-market paperback is about 0.61),
/// and the owner's device crops its local image to fill the frame, centred.
/// Padding such a cover would show readers thin bands the owner never sees.
/// Within 10 % (ratios 0.60 to 0.73) the centred crop cuts at most 10 % of
/// one axis; further away it could cut a title, so the cover stays whole.
const CROP_MAX_RATIO_GAP: f64 = 0.10;

/// Quality steps tried in order when the output exceeds the soft size cap.
const QUALITY_STEPS: [u8; 3] = [COVER_JPEG_QUALITY, 75, 65];

/// Hard size cap for a cover whose bytes ride an account-sync lane (ADR-046).
///
/// The hub caps a lane blob at 64 KiB of base64. Working back through the
/// transport: base64 expands by 4/3, AES-256-GCM adds a 12-byte nonce and a
/// 16-byte tag, and `account_keys::seal_entity` pads the plaintext up to the
/// next size bucket — a multiple of 16384 once past 16 KiB. The largest bucket
/// whose sealed, base64-encoded form still fits 64 KiB is 32768; the next one
/// (49152) overshoots by a few dozen bytes. Leaving room for the msgpack lane
/// frame around the image, an image under ~31 KiB keeps the padded plaintext
/// inside the 32768 bucket. `account_sync_engine` has a test that seals a
/// worst-case cover at this cap and asserts the result fits the hub limit.
pub const COVER_SYNC_CAP_BYTES: usize = 31 * 1024;

/// Quality ladder for the sync re-encode. Steps reach lower than the serve
/// ladder so a 300x450 cover can be squeezed under `COVER_SYNC_CAP_BYTES`.
const SYNC_QUALITY_STEPS: [u8; 5] = [80, 70, 60, 50, 40];

/// Decode an arbitrary image and bring it to exactly 300x450, then re-encode
/// as JPEG. A source close to 2:3 (see `CROP_MAX_RATIO_GAP`) is scaled to
/// cover the frame and cropped around its centre, as the owner's device shows
/// it. Any other source is resized to fit while keeping its aspect ratio and
/// padded with a solid white or black canvas (chosen by mean luminance of the
/// resized image).
///
/// The fixed output aspect ratio is what lets every peer render the same
/// cover identically: a non-2:3 source would otherwise be cropped differently
/// by each client's image widget. Padding with a uniform colour keeps the
/// JPEG size down because flat regions compress extremely well.
///
/// If the first encode exceeds the soft size cap, retries at lower quality
/// steps before returning the smallest result obtained.
///
/// This is CPU-bound; callers running inside an async context should invoke
/// it from `tokio::task::spawn_blocking`.
pub fn resize_to_jpeg_thumbnail(input: &[u8]) -> Result<Vec<u8>, String> {
    let cover = decode_orient_fit(input)?;
    let (w, h) = cover.dimensions();

    let mut best: Option<Vec<u8>> = None;
    for quality in QUALITY_STEPS {
        let buf = encode_jpeg(&cover, w, h, quality)?;

        let fits_cap = buf.len() <= COVER_SIZE_CAP_BYTES;
        let is_smaller = best.as_ref().is_none_or(|b| buf.len() < b.len());

        if fits_cap {
            return Ok(buf);
        }
        if is_smaller {
            best = Some(buf);
        }
    }

    best.ok_or_else(|| "no encode attempt succeeded".to_string())
}

/// Re-encode `input` as a 300x450 JPEG that fits within `COVER_SYNC_CAP_BYTES`,
/// for transport over an account-sync lane (ADR-046).
///
/// Returns the highest-quality step that fits the cap as `Ok(Some(bytes))`,
/// `Ok(None)` when even the lowest step is still too large (the caller skips
/// this cover — the peer keeps a placeholder rather than receiving an oversized
/// lane the hub would reject), or `Err` when the input cannot be decoded.
///
/// Shares the decode/orient/fit pipeline with `resize_to_jpeg_thumbnail`, so a
/// synced cover is the same deterministic 300x450 thumbnail every peer renders.
/// CPU-bound; callers in an async context should run it on a blocking thread.
pub fn resize_to_jpeg_thumbnail_for_sync(input: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let cover = decode_orient_fit(input)?;
    let (w, h) = cover.dimensions();

    for quality in SYNC_QUALITY_STEPS {
        let buf = encode_jpeg(&cover, w, h, quality)?;
        if buf.len() <= COVER_SYNC_CAP_BYTES {
            return Ok(Some(buf));
        }
    }
    Ok(None)
}

/// Decode an arbitrary image, bake in its EXIF orientation, and bring it to
/// exactly 300x450 (see `fit_to_target`). The single chokepoint both encoders
/// share so serve-side and sync-side covers come from identical pixels.
fn decode_orient_fit(input: &[u8]) -> Result<RgbImage, String> {
    if input.len() > COVER_MAX_INPUT_BYTES {
        return Err(format!(
            "input too large: {} bytes (max {})",
            input.len(),
            COVER_MAX_INPUT_BYTES
        ));
    }

    let reader = ImageReader::new(Cursor::new(input))
        .with_guessed_format()
        .map_err(|e| format!("guess format: {e}"))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("into_decoder: {e}"))?;
    // iPhones (and many cameras) store sensor-native pixels and put the
    // logical rotation in an EXIF Orientation tag. If we skip this step the
    // re-encoded thumbnail looks rotated 90° to peers, with pad-coloured
    // bands above/below where the rotated content used to fit.
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| format!("decode: {e}"))?;
    img.apply_orientation(orientation);

    Ok(fit_to_target(img))
}

/// Brings an oriented image to exactly 300x450: a centred crop that fills the
/// frame when its aspect ratio is close to 2:3, otherwise the whole image on
/// a padded canvas.
fn fit_to_target(img: DynamicImage) -> RgbImage {
    let (w, h) = (img.width(), img.height());
    if is_close_to_target_ratio(w, h) {
        // The crop is a view and the downscale reads it once, so a large scan
        // is never copied or resampled at full size. Any other pixel format
        // is read through the same view rather than converted up front, which
        // would copy the whole source.
        let (x, y, crop_w, crop_h) = centred_target_window(w, h);
        return match img {
            DynamicImage::ImageRgb8(rgb) => {
                let window = imageops::crop_imm(&rgb, x, y, crop_w, crop_h);
                imageops::thumbnail(&*window, COVER_MAX_WIDTH, COVER_MAX_HEIGHT)
            }
            other => {
                let window = imageops::crop_imm(&other, x, y, crop_w, crop_h);
                let thumb = imageops::thumbnail(&*window, COVER_MAX_WIDTH, COVER_MAX_HEIGHT);
                DynamicImage::ImageRgba8(thumb).into_rgb8()
            }
        };
    }
    let resized = img.thumbnail(COVER_MAX_WIDTH, COVER_MAX_HEIGHT).to_rgb8();
    pad_to_target(&resized, COVER_MAX_WIDTH, COVER_MAX_HEIGHT)
}

/// Whether a `w` x `h` image is within `CROP_MAX_RATIO_GAP` of the 2:3 target.
fn is_close_to_target_ratio(w: u32, h: u32) -> bool {
    if w == 0 || h == 0 {
        return false;
    }
    let target = f64::from(COVER_MAX_WIDTH) / f64::from(COVER_MAX_HEIGHT);
    let ratio = f64::from(w) / f64::from(h);
    (ratio - target).abs() / target <= CROP_MAX_RATIO_GAP
}

/// The largest centred 2:3 window of a `w` x `h` image, as (x, y, width,
/// height).
fn centred_target_window(w: u32, h: u32) -> (u32, u32, u32, u32) {
    let (w64, h64) = (u64::from(w), u64::from(h));
    let (crop_w, crop_h) = if w64 * 3 > h64 * 2 {
        (h64 * 2 / 3, h64)
    } else {
        (w64, w64 * 3 / 2)
    };
    // Both sides are at most the image's own, so they fit back in u32.
    (
        ((w64 - crop_w) / 2) as u32,
        ((h64 - crop_h) / 2) as u32,
        crop_w as u32,
        crop_h as u32,
    )
}

/// Encode a 300x450 RGB cover as JPEG at `quality`.
fn encode_jpeg(cover: &RgbImage, w: u32, h: u32, quality: u8) -> Result<Vec<u8>, String> {
    let mut buf: Vec<u8> = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
    encoder
        .encode(cover.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("encode q={quality}: {e}"))?;
    Ok(buf)
}

/// Pads `src` onto a `target_w` x `target_h` canvas, centred. The pad colour
/// is solid white or black, picked by the mean luminance of the source so
/// the padding blends with the dominant tone of the cover.
fn pad_to_target(src: &RgbImage, target_w: u32, target_h: u32) -> RgbImage {
    let (w, h) = src.dimensions();
    if w == target_w && h == target_h {
        return src.clone();
    }

    let pad_colour = pick_pad_colour(src);
    let mut canvas = RgbImage::from_pixel(target_w, target_h, pad_colour);

    // Integer division centres the content; any 1-pixel remainder sits on
    // the bottom/right which is imperceptible at this scale.
    let offset_x = (target_w.saturating_sub(w)) / 2;
    let offset_y = (target_h.saturating_sub(h)) / 2;

    for (x, y, pixel) in src.enumerate_pixels() {
        canvas.put_pixel(offset_x + x, offset_y + y, *pixel);
    }
    canvas
}

/// Picks a padding colour (pure white or pure black) based on the mean
/// luminance of the source. ITU-R BT.601 weighting matches how the human
/// eye perceives brightness, so the pad tone blends with the dominant
/// impression of the cover rather than its raw pixel average.
fn pick_pad_colour(src: &RgbImage) -> Rgb<u8> {
    let (w, h) = src.dimensions();
    let pixel_count = (w as u64) * (h as u64);
    if pixel_count == 0 {
        return Rgb([255, 255, 255]);
    }

    let mut sum: u64 = 0;
    for p in src.pixels() {
        // Scale weights by 1000 to keep integer math; max per-pixel contribution
        // is 255 * 1000 = 255_000 which stays well inside u64 even for 300*450.
        let y = 299 * (p[0] as u64) + 587 * (p[1] as u64) + 114 * (p[2] as u64);
        sum += y;
    }
    let mean = sum / (pixel_count * 1000);

    if mean > 128 {
        Rgb([255, 255, 255])
    } else {
        Rgb([0, 0, 0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, RgbImage};

    fn encode_png(img: &DynamicImage) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        buf.into_inner()
    }

    fn encode_jpeg_quality(img: &DynamicImage, quality: u8) -> Vec<u8> {
        let rgb = img.to_rgb8();
        let (w, h) = rgb.dimensions();
        let mut buf = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
        encoder
            .encode(rgb.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        buf
    }

    /// Build a deterministic RGB image resembling a real book cover:
    /// smooth gradients with low-frequency variation. Compresses to JPEG at
    /// rates comparable to real-world photos.
    fn cover_like_image(w: u32, h: u32) -> DynamicImage {
        let mut img = RgbImage::new(w, h);
        let wf = w as f32;
        let hf = h as f32;
        for (x, y, p) in img.enumerate_pixels_mut() {
            let u = x as f32 / wf;
            let v = y as f32 / hf;
            let r = (128.0 + 80.0 * (u * std::f32::consts::PI).sin()) as u8;
            let g = (128.0 + 80.0 * (v * std::f32::consts::PI * 2.0).cos()) as u8;
            let b = (128.0 + 60.0 * ((u + v) * std::f32::consts::PI).sin()) as u8;
            *p = image::Rgb([r, g, b]);
        }
        DynamicImage::ImageRgb8(img)
    }

    fn solid_color_image(w: u32, h: u32, color: [u8; 3]) -> DynamicImage {
        let mut img = RgbImage::new(w, h);
        for p in img.pixels_mut() {
            *p = image::Rgb(color);
        }
        DynamicImage::ImageRgb8(img)
    }

    #[test]
    fn resizes_large_2_3_png_to_exact_target() {
        let src = cover_like_image(1200, 1800);
        let png = encode_png(&src);

        let out = resize_to_jpeg_thumbnail(&png).expect("resize");

        // Output is JPEG
        assert!(out.starts_with(&[0xFF, 0xD8, 0xFF]));

        let decoded = image::load_from_memory(&out).unwrap();
        assert_eq!(decoded.width(), COVER_MAX_WIDTH);
        assert_eq!(decoded.height(), COVER_MAX_HEIGHT);
    }

    #[test]
    fn pads_square_input_to_2_3_box() {
        let src = cover_like_image(300, 300);
        let png = encode_png(&src);

        let out = resize_to_jpeg_thumbnail(&png).unwrap();
        let decoded = image::load_from_memory(&out).unwrap();

        assert_eq!(decoded.width(), COVER_MAX_WIDTH);
        assert_eq!(decoded.height(), COVER_MAX_HEIGHT);
    }

    #[test]
    fn pads_landscape_input_to_2_3_box() {
        let src = cover_like_image(450, 300);
        let png = encode_png(&src);

        let out = resize_to_jpeg_thumbnail(&png).unwrap();
        let decoded = image::load_from_memory(&out).unwrap();

        assert_eq!(decoded.width(), COVER_MAX_WIDTH);
        assert_eq!(decoded.height(), COVER_MAX_HEIGHT);
    }

    #[test]
    fn pads_narrow_portrait_to_2_3_box() {
        let src = cover_like_image(300, 400);
        let png = encode_png(&src);

        let out = resize_to_jpeg_thumbnail(&png).unwrap();
        let decoded = image::load_from_memory(&out).unwrap();

        assert_eq!(decoded.width(), COVER_MAX_WIDTH);
        assert_eq!(decoded.height(), COVER_MAX_HEIGHT);
    }

    /// A pad pixel is pure white or pure black, give or take JPEG noise.
    fn looks_like_pad(p: &image::Rgb<u8>) -> bool {
        p.0.iter().all(|&c| c <= 16) || p.0.iter().all(|&c| c >= 239)
    }

    /// Pixels on the outer edge of `img`: where a pad band would show.
    fn edge_pixels(img: &RgbImage) -> Vec<image::Rgb<u8>> {
        let (w, h) = img.dimensions();
        let rows = (0..w).flat_map(|x| [*img.get_pixel(x, 0), *img.get_pixel(x, h - 1)]);
        let cols = (0..h).flat_map(|y| [*img.get_pixel(0, y), *img.get_pixel(w - 1, y)]);
        rows.chain(cols).collect()
    }

    fn assert_fills_frame(out: &[u8], label: &str) {
        let decoded = image::load_from_memory(out).unwrap().to_rgb8();
        assert_eq!(decoded.width(), COVER_MAX_WIDTH, "{label}");
        assert_eq!(decoded.height(), COVER_MAX_HEIGHT, "{label}");
        let pad = edge_pixels(&decoded).into_iter().find(looks_like_pad);
        assert!(pad.is_none(), "{label}: pad pixel on the edge: {pad:?}");
    }

    #[test]
    fn crops_covers_close_to_2_3_to_fill_the_frame() {
        // A real cover is rarely exact 2:3: a mass-market paperback is about
        // 0.61. Within the tolerance the cover fills the frame, the way the
        // owner's device shows it, with no pad band on any edge. Small sources
        // are scaled up to fill too.
        for (w, h) in [(610, 1000), (650, 1000), (700, 1000), (122, 200)] {
            let png = encode_png(&cover_like_image(w, h));
            let label = format!("{w}x{h}");

            assert_fills_frame(&resize_to_jpeg_thumbnail(&png).unwrap(), &label);
            let synced = resize_to_jpeg_thumbnail_for_sync(&png)
                .unwrap()
                .expect("fits the sync cap");
            assert_fills_frame(&synced, &label);
        }
    }

    #[test]
    fn the_crop_threshold_sits_at_ratios_0_60_and_0_73() {
        // 600x1000 and 733x1000 are the last ratios cropped on each side of
        // 2:3; one pixel further out, the cover is padded.
        assert!(is_close_to_target_ratio(600, 1000));
        assert!(is_close_to_target_ratio(733, 1000));
        assert!(!is_close_to_target_ratio(599, 1000));
        assert!(!is_close_to_target_ratio(734, 1000));
        assert!(!is_close_to_target_ratio(0, 1000));
        assert!(!is_close_to_target_ratio(1000, 0));
    }

    #[test]
    fn an_exact_2_3_cover_gets_the_same_pixels_as_before_cropping_existed() {
        // Before near-2:3 covers were cropped, every source went through
        // `thumbnail`. An 8-bit cover already in 2:3 must come out unchanged,
        // so nothing already shared looks different once sent again. (A
        // 16-bit source may differ by one level: it is now reduced to 8 bits
        // before the averaging rather than after.)
        for (w, h) in [(1200, 1800), (300, 450), (200, 300)] {
            let src = cover_like_image(w, h);
            let before = src.thumbnail(COVER_MAX_WIDTH, COVER_MAX_HEIGHT).to_rgb8();
            assert_eq!(fit_to_target(src), before, "{w}x{h}");
        }
    }

    #[test]
    fn a_grey_or_transparent_cover_is_cropped_like_its_rgb_twin() {
        // Greyscale JPEGs decode to luma, PNGs often to RGBA: they take the
        // path that reads the source through a view, and must land on the
        // same pixels as the RGB fast path.
        let rgb = cover_like_image(650, 1000);
        let expected = fit_to_target(DynamicImage::ImageRgb8(rgb.to_rgb8()));
        assert_eq!(
            fit_to_target(DynamicImage::ImageRgba8(rgb.to_rgba8())),
            expected
        );

        let grey = DynamicImage::ImageLuma8(rgb.to_luma8());
        let grey_expected = fit_to_target(DynamicImage::ImageRgb8(grey.to_rgb8()));
        let out = fit_to_target(grey);
        assert_eq!(out.dimensions(), (COVER_MAX_WIDTH, COVER_MAX_HEIGHT));
        assert_eq!(out, grey_expected);
    }

    #[test]
    fn pads_covers_far_from_2_3_as_before() {
        // Square, panoramic, and a portrait just outside the tolerance stay
        // whole: the corner of the frame is a pad band.
        for (w, h) in [(300, 300), (900, 300), (550, 1000)] {
            let png = encode_png(&cover_like_image(w, h));

            let out = resize_to_jpeg_thumbnail(&png).unwrap();
            let decoded = image::load_from_memory(&out).unwrap().to_rgb8();

            assert_eq!(decoded.width(), COVER_MAX_WIDTH);
            assert_eq!(decoded.height(), COVER_MAX_HEIGHT);
            let corner = decoded.get_pixel(0, 0);
            assert!(looks_like_pad(corner), "{w}x{h}: corner {corner:?}");
        }
    }

    #[test]
    fn a_cropped_photo_cover_stays_under_both_caps() {
        // A cropped cover keeps detail all the way to its edges, where a padded
        // one had flat bands: it must still fit both size caps.
        let mut img = cover_like_image(1220, 2000).to_rgb8();
        for (x, y, p) in img.enumerate_pixels_mut() {
            // Mild grain, as on a photographed cover.
            let n = (x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503)) % 13;
            for c in p.0.iter_mut() {
                *c = c.saturating_add(n as u8);
            }
        }
        let jpeg_in = encode_jpeg_quality(&DynamicImage::ImageRgb8(img), 92);

        let served = resize_to_jpeg_thumbnail(&jpeg_in).unwrap();
        assert!(
            served.len() <= COVER_SIZE_CAP_BYTES,
            "served {} bytes",
            served.len()
        );
        let synced = resize_to_jpeg_thumbnail_for_sync(&jpeg_in)
            .unwrap()
            .expect("fits the sync cap");
        assert!(synced.len() <= COVER_SYNC_CAP_BYTES);
    }

    #[test]
    fn uses_white_padding_for_light_sources() {
        // Solid light gray (luminance ~220) must trigger white padding.
        let src = solid_color_image(300, 300, [220, 220, 220]);
        let png = encode_png(&src);

        let out = resize_to_jpeg_thumbnail(&png).unwrap();
        let decoded = image::load_from_memory(&out).unwrap().to_rgb8();

        // Source 300x300 sits centered in 300x450 with 75px pad above/below.
        // Sample a pixel well inside the top pad band.
        let pad_pixel = decoded.get_pixel(150, 5);
        assert!(
            pad_pixel[0] > 200 && pad_pixel[1] > 200 && pad_pixel[2] > 200,
            "expected near-white padding for light source, got {:?}",
            pad_pixel
        );
    }

    #[test]
    fn uses_black_padding_for_dark_sources() {
        let src = solid_color_image(300, 300, [30, 30, 30]);
        let png = encode_png(&src);

        let out = resize_to_jpeg_thumbnail(&png).unwrap();
        let decoded = image::load_from_memory(&out).unwrap().to_rgb8();

        let pad_pixel = decoded.get_pixel(150, 5);
        assert!(
            pad_pixel[0] < 50 && pad_pixel[1] < 50 && pad_pixel[2] < 50,
            "expected near-black padding for dark source, got {:?}",
            pad_pixel
        );
    }

    /// Manual sanity check for the padding pipeline. Reads `/tmp/src.jpg`
    /// (or any format supported by the `image` crate) and writes the
    /// padded + re-encoded JPEG to `/tmp/cover_out.jpg` so the developer
    /// can inspect the result visually.
    ///
    /// Run with:
    ///   cp <some photo> /tmp/src.jpg
    ///   cargo test --lib -- --ignored manual_padding_check --nocapture
    ///   open /tmp/cover_out.jpg
    ///   sips -g pixelWidth -g pixelHeight /tmp/cover_out.jpg
    #[test]
    #[ignore = "manual visual check: writes /tmp/cover_out.jpg"]
    fn manual_padding_check() {
        let input = std::fs::read("/tmp/src.jpg")
            .expect("missing /tmp/src.jpg - copy a non-2:3 photo there first");

        let out = resize_to_jpeg_thumbnail(&input).expect("resize failed");
        std::fs::write("/tmp/cover_out.jpg", &out).expect("write output");

        let decoded = image::load_from_memory(&out).unwrap();
        println!(
            "wrote /tmp/cover_out.jpg: {}x{}, {} bytes",
            decoded.width(),
            decoded.height(),
            out.len()
        );
        assert_eq!(decoded.width(), COVER_MAX_WIDTH);
        assert_eq!(decoded.height(), COVER_MAX_HEIGHT);
    }

    #[test]
    fn padded_output_stays_under_soft_cap() {
        // Padding adds 150px of uniform color to a 300x300 source. Uniform
        // regions compress very well in JPEG so the soft cap still holds.
        let src = cover_like_image(300, 300);
        let png = encode_png(&src);

        let out = resize_to_jpeg_thumbnail(&png).unwrap();
        assert!(
            out.len() <= COVER_SIZE_CAP_BYTES,
            "padded output {} bytes exceeds soft cap {}",
            out.len(),
            COVER_SIZE_CAP_BYTES,
        );
    }

    #[test]
    fn stays_under_soft_cap_on_typical_input() {
        let src = cover_like_image(600, 900);
        let png = encode_png(&src);

        let out = resize_to_jpeg_thumbnail(&png).unwrap();
        assert!(
            out.len() <= COVER_SIZE_CAP_BYTES,
            "output {} bytes exceeds soft cap {}",
            out.len(),
            COVER_SIZE_CAP_BYTES,
        );
    }

    #[test]
    fn rejects_input_over_hard_cap() {
        let oversized = vec![0u8; COVER_MAX_INPUT_BYTES + 1];
        let err = resize_to_jpeg_thumbnail(&oversized).unwrap_err();
        assert!(err.contains("too large"), "unexpected error: {err}");
    }

    #[test]
    fn sync_reencode_fits_cap_and_is_a_valid_thumbnail() {
        let src = cover_like_image(600, 900);
        let jpeg_in = encode_jpeg_quality(&src, 95);

        let out = resize_to_jpeg_thumbnail_for_sync(&jpeg_in)
            .unwrap()
            .expect("a typical cover must fit the sync cap");
        assert!(
            out.len() <= COVER_SYNC_CAP_BYTES,
            "sync output {} bytes exceeds cap {}",
            out.len(),
            COVER_SYNC_CAP_BYTES,
        );
        let decoded = image::load_from_memory(&out).unwrap();
        assert_eq!(decoded.width(), COVER_MAX_WIDTH);
        assert_eq!(decoded.height(), COVER_MAX_HEIGHT);
    }

    #[test]
    fn sync_reencode_never_returns_oversized_bytes() {
        // High-frequency noise is the JPEG worst case. The function must either
        // fit the cap or return None — never hand back an oversized buffer that
        // the hub would reject for the whole push.
        let mut img = RgbImage::new(300, 450);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let n = (x
                .wrapping_mul(2654435761)
                .wrapping_add(y.wrapping_mul(40503))) as u8;
            *p = image::Rgb([n, n.wrapping_mul(3), n.wrapping_mul(7)]);
        }
        let png = encode_png(&DynamicImage::ImageRgb8(img));

        // None = could not be squeezed under the cap; the caller then skips it.
        if let Some(out) = resize_to_jpeg_thumbnail_for_sync(&png).unwrap() {
            assert!(out.len() <= COVER_SYNC_CAP_BYTES);
        }
    }

    #[test]
    fn sync_reencode_rejects_invalid_image_bytes() {
        assert!(resize_to_jpeg_thumbnail_for_sync(b"not an image").is_err());
    }

    #[test]
    fn rejects_invalid_image_bytes() {
        let garbage = b"this is not an image";
        assert!(resize_to_jpeg_thumbnail(garbage).is_err());
    }

    #[test]
    fn accepts_jpeg_input_and_re_encodes() {
        // Simulate a user-uploaded JPEG that is already reasonable size.
        let src = cover_like_image(400, 600);
        let jpeg_in = encode_jpeg_quality(&src, 90);

        let out = resize_to_jpeg_thumbnail(&jpeg_in).unwrap();
        assert!(out.starts_with(&[0xFF, 0xD8, 0xFF]));
        assert!(out.len() <= COVER_SIZE_CAP_BYTES);
    }

    /// Wraps a plain JPEG with a minimal APP1/EXIF segment carrying a single
    /// Orientation tag. Lets us simulate the kind of JPEG iPhones produce
    /// (sensor-native landscape pixels + EXIF orientation tag) without
    /// pulling in an EXIF writer dependency.
    fn jpeg_with_exif_orientation(rgb: &RgbImage, exif_orientation: u8) -> Vec<u8> {
        let (w, h) = rgb.dimensions();
        let mut jpeg = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, 90);
        encoder
            .encode(rgb.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();

        // EXIF payload: TIFF header (little-endian) + one IFD0 entry.
        let mut payload: Vec<u8> = Vec::new();
        payload.extend_from_slice(b"Exif\0\0");
        payload.extend_from_slice(&[0x49, 0x49, 0x2A, 0x00]); // "II", magic 42
        payload.extend_from_slice(&[0x08, 0x00, 0x00, 0x00]); // IFD0 offset
        payload.extend_from_slice(&[0x01, 0x00]); // 1 entry
        payload.extend_from_slice(&[0x12, 0x01]); // tag 0x0112 = Orientation
        payload.extend_from_slice(&[0x03, 0x00]); // type SHORT
        payload.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // count 1
        payload.extend_from_slice(&[exif_orientation, 0x00, 0x00, 0x00]);
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // next IFD = 0

        let segment_len: u16 = (payload.len() + 2) as u16;
        let mut app1: Vec<u8> = Vec::with_capacity(payload.len() + 4);
        app1.extend_from_slice(&[0xFF, 0xE1]);
        app1.extend_from_slice(&segment_len.to_be_bytes());
        app1.extend_from_slice(&payload);

        // Insert APP1 immediately after SOI (FF D8).
        let mut out = Vec::with_capacity(jpeg.len() + app1.len());
        out.extend_from_slice(&jpeg[..2]);
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn applies_exif_orientation_rotate90() {
        // Reproduces the iPhone "rotated cover with two black bands" bug.
        //
        // Pixels are stored as 600x400 landscape, but the EXIF Orientation
        // tag (value 6 = Rotate90 CW) declares the logical image is 400x600
        // portrait. After applying the orientation the image is exact 2:3
        // and fits 300x450 with NO padding bands.
        //
        // Without the EXIF fix, the decoder yields raw 600x400 pixels:
        // thumbnail() shrinks them to ~300x200, pad_to_target() then adds
        // two pad-coloured bands above and below the content. The assertions
        // below sample the centre column near top and bottom, where those
        // bands would land.
        let rgb = RgbImage::from_pixel(600, 400, image::Rgb([200, 50, 50]));
        let jpeg_in = jpeg_with_exif_orientation(&rgb, 6);

        let out = resize_to_jpeg_thumbnail(&jpeg_in).expect("resize");
        let decoded = image::load_from_memory(&out).unwrap().to_rgb8();

        assert_eq!(decoded.width(), COVER_MAX_WIDTH);
        assert_eq!(decoded.height(), COVER_MAX_HEIGHT);

        let top = decoded.get_pixel(150, 10);
        assert!(
            top[0] > 100 && top[1] < 120 && top[2] < 120,
            "expected reddish pixel near top (no padding band), got {top:?}",
        );
        let bottom = decoded.get_pixel(150, 440);
        assert!(
            bottom[0] > 100 && bottom[1] < 120 && bottom[2] < 120,
            "expected reddish pixel near bottom (no padding band), got {bottom:?}",
        );
    }

    /// Marker codes of the segments a JPEG carries before its image data.
    fn jpeg_header_markers(jpeg: &[u8]) -> Vec<u8> {
        assert_eq!(jpeg[..2], [0xFF, 0xD8], "not a JPEG");
        let mut markers = Vec::new();
        let mut at = 2;
        while at + 4 <= jpeg.len() {
            assert_eq!(jpeg[at], 0xFF, "segment expected at offset {at}");
            let marker = jpeg[at + 1];
            markers.push(marker);
            // Start of scan: what follows is image data, not segments.
            if marker == 0xDA {
                break;
            }
            let len = u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]) as usize;
            at += 2 + len;
        }
        markers
    }

    #[test]
    fn a_thumbnail_carries_none_of_the_metadata_of_its_source() {
        // A photo taken with a phone can hold the place it was taken at, the
        // device and the date. A thumbnail is handed to peers, to the hub and
        // to the account's other devices: it must be made of pixels alone.
        // Only a JFIF header (APP0) may come before the image tables; EXIF and
        // XMP (APP1), a colour profile (APP2), IPTC (APP13) and a comment
        // (COM) must not survive.
        let rgb = RgbImage::from_pixel(600, 400, image::Rgb([200, 50, 50]));
        let jpeg_in = jpeg_with_exif_orientation(&rgb, 6);
        assert!(
            jpeg_header_markers(&jpeg_in).contains(&0xE1),
            "the source must carry an EXIF segment for this test to mean anything",
        );

        let served = resize_to_jpeg_thumbnail(&jpeg_in).expect("resize");
        let synced = resize_to_jpeg_thumbnail_for_sync(&jpeg_in)
            .expect("resize for sync")
            .expect("fits the sync cap");

        for (name, out) in [("served", served), ("synced", synced)] {
            let carried: Vec<u8> = jpeg_header_markers(&out)
                .into_iter()
                .filter(|m| (0xE1..=0xEF).contains(m) || *m == 0xFE)
                .collect();
            assert!(
                carried.is_empty(),
                "{name} thumbnail carries metadata segments: {carried:02X?}",
            );
            assert!(
                !out.windows(4).any(|w| w == b"Exif"),
                "{name} thumbnail still names an EXIF block",
            );
        }
    }
}
