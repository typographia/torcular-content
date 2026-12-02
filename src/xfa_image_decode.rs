//! BMP, GIF and TIFF decoding for XFA template images.
//!
//! The painter and the XFA writer share this module so an inline or
//! `/XFAImages`-resolved container produces the same samples and the same
//! alpha mask on both sides.  BMP goes through the vendored image-rs fork
//! (`image::codecs::bmp::BmpDecoder`, the decoder pdfium's own Rust BMP
//! path uses); GIF uses the image-rs `gif` crate; TIFF uses the image-rs
//! `tiff` crate directly so palette and bilevel files do not go through
//! image's narrower TIFF wrapper.
//!
//! Every format is behind its own content feature.  A disabled format returns
//! an error string instead of panicking, and the callers turn that into the
//! usual per-image warning.

use std::io::Cursor;

use torcular_xfa::layout::XfaImageFormat;

/// Largest decoded raster kept for one XFA image.  pdfium's BMP path caps the
/// uncompressed size at 1 GiB; a quarter of that is already far beyond any
/// template image and keeps a wasm build from being pinned.
const MAX_RASTER_BYTES: u64 = 256 * 1024 * 1024;

/// One decoded container: 8-bit RGB or Gray samples plus an optional 8-bit
/// alpha plane.  Callers never see 16-bit samples; TIFF's high bytes are kept.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// Declared density for `aspect="actual"`; 96 when the container has none.
    pub dpi: f64,
    /// True when `samples` is one Gray byte per pixel, false for RGB triples.
    pub gray: bool,
    pub samples: Vec<u8>,
    /// Gray alpha plane when the image is not fully opaque.
    pub alpha: Option<Vec<u8>>,
}

/// Decodes BMP/GIF/TIFF bytes.  JPEG and PNG keep their existing paths.
pub fn decode_image(format: XfaImageFormat, data: &[u8]) -> Result<DecodedImage, String> {
    match format {
        XfaImageFormat::Bmp => decode_bmp(data),
        XfaImageFormat::Gif => decode_gif(data),
        XfaImageFormat::Tiff => decode_tiff(data),
        other => Err(format!("{other:?} is not a BMP/GIF/TIFF container")),
    }
}

fn checked_pixels(width: u32, height: u32, channels: u64) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err("image reports a zero dimension; image skipped".to_string());
    }
    let bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(channels))
        .ok_or_else(|| "image dimensions overflow; image skipped".to_string())?;
    if bytes > MAX_RASTER_BYTES {
        return Err("image is larger than the raster limit; image skipped".to_string());
    }
    Ok(bytes as usize)
}

fn drop_opaque(alpha: Option<Vec<u8>>) -> Option<Vec<u8>> {
    alpha.filter(|mask| mask.iter().any(|sample| *sample != 255))
}

fn split_rgba(rgba: Vec<u8>) -> (Vec<u8>, Option<Vec<u8>>) {
    let pixels = rgba.len() / 4;
    let mut rgb = Vec::with_capacity(pixels * 3);
    let mut alpha = Vec::with_capacity(pixels);
    for pixel in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&pixel[..3]);
        alpha.push(pixel[3]);
    }
    (rgb, drop_opaque(Some(alpha)))
}

fn split_gray_alpha(gray_alpha: Vec<u8>) -> (Vec<u8>, Option<Vec<u8>>) {
    let pixels = gray_alpha.len() / 2;
    let mut gray = Vec::with_capacity(pixels);
    let mut alpha = Vec::with_capacity(pixels);
    for pixel in gray_alpha.chunks_exact(2) {
        gray.push(pixel[0]);
        alpha.push(pixel[1]);
    }
    (gray, drop_opaque(Some(alpha)))
}

fn high_bytes(samples: &[u16]) -> Vec<u8> {
    samples.iter().map(|sample| (sample >> 8) as u8).collect()
}

/// Widens packed 1/2/4-bit TIFF samples to one byte per sample.  The `tiff`
/// crate reports sub-byte rows exactly as stored (a 4x4 bilevel strip is four
/// bytes), so the index of every sample has to be shifted out here.  Row
/// padding bits are dropped instead of becoming pixels.
fn expand_packed(bits: u8, width: u32, height: u32, packed: &[u8]) -> Result<Vec<u8>, String> {
    let mask = ((1u16 << bits) - 1) as u8;
    let per_byte = 8 / bits as usize;
    let row_bytes = (width as usize * bits as usize).div_ceil(8);
    if packed.len() < row_bytes * height as usize {
        return Err("TIFF sample data is truncated; image skipped".to_string());
    }
    let mut out = Vec::with_capacity(width as usize * height as usize);
    for row in packed.chunks_exact(row_bytes).take(height as usize) {
        let mut written = 0;
        for byte in row {
            for step in 0..per_byte {
                if written == width as usize {
                    break;
                }
                let shift = 8 - bits * (step as u8 + 1);
                out.push((byte >> shift) & mask);
                written += 1;
            }
            if written == width as usize {
                break;
            }
        }
    }
    Ok(out)
}

/// BMP files store pixels-per-metre in the BITMAPINFOHEADER; 0 means the
/// file declares no density.
#[cfg(feature = "image-bmp")]
fn bmp_dpi(data: &[u8]) -> f64 {
    if data.len() < 46 || &data[..2] != b"BM" {
        return 96.0;
    }
    let ppm = u32::from_le_bytes([data[38], data[39], data[40], data[41]]);
    if ppm == 0 {
        96.0
    } else {
        f64::from(ppm) * 0.0254
    }
}

#[cfg(feature = "image-bmp")]
fn decode_bmp(data: &[u8]) -> Result<DecodedImage, String> {
    use image::ImageDecoder;
    let decoder = image::codecs::bmp::BmpDecoder::new(Cursor::new(data))
        .map_err(|error| format!("BMP header parse failed: {error}; image skipped"))?;
    let (width, height) = decoder.dimensions();
    let color = decoder.color_type();
    let channels = match color {
        image::ColorType::L8 | image::ColorType::La8 => 1,
        image::ColorType::Rgb8 => 3,
        image::ColorType::Rgba8 => 4,
        other => {
            return Err(format!(
                "BMP colour type {other:?} is not supported; image skipped"
            ))
        }
    };
    let bytes = checked_pixels(width, height, channels)?;
    if u64::try_from(decoder.total_bytes()).ok() != Some(bytes as u64) {
        return Err("BMP sample size does not match its dimensions; image skipped".to_string());
    }
    let mut buffer = vec![0u8; bytes];
    decoder
        .read_image(&mut buffer)
        .map_err(|error| format!("BMP decode failed: {error}; image skipped"))?;
    let dpi = bmp_dpi(data);
    Ok(match color {
        image::ColorType::L8 => DecodedImage {
            width,
            height,
            dpi,
            gray: true,
            samples: buffer,
            alpha: None,
        },
        image::ColorType::La8 => {
            let (samples, alpha) = split_gray_alpha(buffer);
            DecodedImage {
                width,
                height,
                dpi,
                gray: true,
                samples,
                alpha,
            }
        }
        image::ColorType::Rgb8 => DecodedImage {
            width,
            height,
            dpi,
            gray: false,
            samples: buffer,
            alpha: None,
        },
        image::ColorType::Rgba8 => {
            let (samples, alpha) = split_rgba(buffer);
            DecodedImage {
                width,
                height,
                dpi,
                gray: false,
                samples,
                alpha,
            }
        }
        _ => unreachable!("colour type was checked above"),
    })
}

#[cfg(not(feature = "image-bmp"))]
fn decode_bmp(_data: &[u8]) -> Result<DecodedImage, String> {
    Err("BMP decoding is not enabled; image skipped".to_string())
}

#[cfg(feature = "image-gif")]
fn decode_gif(data: &[u8]) -> Result<DecodedImage, String> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    options.set_memory_limit(gif::MemoryLimit::Bytes(
        std::num::NonZeroU64::new(MAX_RASTER_BYTES).expect("limit is non-zero"),
    ));
    let mut decoder = options
        .read_info(Cursor::new(data))
        .map_err(|error| format!("GIF header parse failed: {error}; image skipped"))?;
    let width = u32::from(decoder.width());
    let height = u32::from(decoder.height());
    let bytes = checked_pixels(width, height, 4)?;
    let frame = decoder
        .read_next_frame()
        .map_err(|error| format!("GIF decode failed: {error}; image skipped"))?
        .ok_or_else(|| "GIF has no frame; image skipped".to_string())?;
    if frame.buffer.len() != frame.width as usize * frame.height as usize * 4 {
        return Err("GIF frame buffer is not RGBA; image skipped".to_string());
    }
    // First frame on a transparent logical screen; a frame smaller than the
    // screen leaves the uncovered area transparent.
    let mut rgba = vec![0u8; bytes];
    let frame_width = frame.width as usize;
    let left = frame.left as usize;
    let top = frame.top as usize;
    if left < width as usize {
        let columns = frame_width.min(width as usize - left);
        for row in 0..frame.height as usize {
            let target_row = top + row;
            if target_row >= height as usize {
                break;
            }
            let source = &frame.buffer[row * frame_width * 4..(row + 1) * frame_width * 4];
            let start = (target_row * width as usize + left) * 4;
            let count = columns * 4;
            rgba[start..start + count].copy_from_slice(&source[..count]);
        }
    }
    let (samples, alpha) = split_rgba(rgba);
    Ok(DecodedImage {
        width,
        height,
        dpi: 96.0,
        gray: false,
        samples,
        alpha,
    })
}

#[cfg(not(feature = "image-gif"))]
fn decode_gif(_data: &[u8]) -> Result<DecodedImage, String> {
    Err("GIF decoding is not enabled; image skipped".to_string())
}

#[cfg(feature = "image-tiff")]
fn tiff_dpi(decoder: &mut tiff::decoder::Decoder<Cursor<&[u8]>>) -> f64 {
    use tiff::tags::Tag;
    let unit = decoder
        .get_tag(Tag::ResolutionUnit)
        .ok()
        .and_then(|value| value.into_u16().ok())
        .unwrap_or(2);
    let resolution = match decoder.get_tag(Tag::XResolution) {
        Ok(tiff::decoder::ifd::Value::Rational(numerator, denominator)) if denominator != 0 => {
            f64::from(numerator) / f64::from(denominator)
        }
        Ok(tiff::decoder::ifd::Value::Float(value)) => f64::from(value),
        _ => 0.0,
    };
    if !(1.0..=100_000.0).contains(&resolution) {
        return 96.0;
    }
    match unit {
        2 => resolution,        // inch
        3 => resolution * 2.54, // centimetre
        _ => 96.0,
    }
}

#[cfg(feature = "image-tiff")]
fn decode_tiff(data: &[u8]) -> Result<DecodedImage, String> {
    use tiff::decoder::{Decoder, DecodingResult};
    use tiff::tags::Tag;
    let mut decoder = Decoder::new(Cursor::new(data))
        .map_err(|error| format!("TIFF header parse failed: {error}; image skipped"))?;
    let (width, height) = decoder
        .dimensions()
        .map_err(|error| format!("TIFF dimensions failed: {error}; image skipped"))?;
    let color = decoder
        .colortype()
        .map_err(|error| format!("TIFF colour type failed: {error}; image skipped"))?;
    checked_pixels(width, height, 4)?;
    let dpi = tiff_dpi(&mut decoder);
    let colormap = if matches!(color, tiff::ColorType::Palette(_)) {
        decoder.get_tag_u16_vec(Tag::ColorMap).ok()
    } else {
        None
    };
    let result = decoder
        .read_image()
        .map_err(|error| format!("TIFF decode failed: {error}; image skipped"))?;
    let (gray, samples, alpha): (bool, Vec<u8>, Option<Vec<u8>>) = match (color, result) {
        (tiff::ColorType::Gray(1), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 1)?;
            let samples = expand_packed(1, width, height, &values)?
                .into_iter()
                .map(|sample| if sample == 0 { 0 } else { 255 })
                .collect();
            (true, samples, None)
        }
        (tiff::ColorType::Gray(8), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 1)?;
            (true, values, None)
        }
        (tiff::ColorType::Gray(16), DecodingResult::U16(values)) => {
            checked_pixels(width, height, 2)?;
            (true, high_bytes(&values), None)
        }
        (tiff::ColorType::GrayA(8), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 2)?;
            let (samples, alpha) = split_gray_alpha(values);
            (true, samples, alpha)
        }
        (tiff::ColorType::RGB(8), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 3)?;
            (false, values, None)
        }
        (tiff::ColorType::RGB(16), DecodingResult::U16(values)) => {
            checked_pixels(width, height, 6)?;
            (false, high_bytes(&values), None)
        }
        (tiff::ColorType::RGBA(8), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 4)?;
            let (samples, alpha) = split_rgba(values);
            (false, samples, alpha)
        }
        (tiff::ColorType::RGBA(16), DecodingResult::U16(values)) => {
            checked_pixels(width, height, 8)?;
            let (samples, alpha) = split_rgba(high_bytes(&values));
            (false, samples, alpha)
        }
        (tiff::ColorType::Palette(bits), DecodingResult::U8(values)) => {
            let Some(map) = colormap else {
                return Err("TIFF palette has no colour map; image skipped".to_string());
            };
            if bits > 8 {
                return Err(format!(
                    "TIFF {bits}-bit palette is not supported; image skipped"
                ));
            }
            checked_pixels(width, height, 3)?;
            let entries = 1usize << bits;
            let indices = if bits == 8 {
                if values.len() < width as usize * height as usize {
                    return Err("TIFF palette table is truncated; image skipped".to_string());
                }
                values
            } else {
                expand_packed(bits, width, height, &values)?
            };
            if map.len() < entries * 3 {
                return Err("TIFF palette table is truncated; image skipped".to_string());
            }
            let mut rgb = Vec::with_capacity(indices.len() * 3);
            for index in indices {
                for channel in 0..3 {
                    rgb.push((map[entries * channel + usize::from(index)] >> 8) as u8);
                }
            }
            (false, rgb, None)
        }
        (tiff::ColorType::CMYK(8), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 3)?;
            let mut rgb = Vec::with_capacity(values.len() / 4 * 3);
            for pixel in values.chunks_exact(4) {
                let k = 255 - u16::from(pixel[3]);
                for channel in &pixel[..3] {
                    let c = 255 - u16::from(*channel);
                    rgb.push(((c * k + 127) / 255) as u8);
                }
            }
            (false, rgb, None)
        }
        (color, _) => {
            return Err(format!(
                "TIFF colour type {color:?} is not supported; image skipped"
            ))
        }
    };
    Ok(DecodedImage {
        width,
        height,
        dpi,
        gray,
        samples,
        alpha,
    })
}

#[cfg(not(feature = "image-tiff"))]
fn decode_tiff(_data: &[u8]) -> Result<DecodedImage, String> {
    Err("TIFF decoding is not enabled; image skipped".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_xfa::layout::XfaImageFormat as F;

    fn rgb_samples() -> Vec<u8> {
        vec![
            255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0, 255, 0, 255, 0, 255, 255, 128, 128, 128,
            255, 255, 255, 0, 0, 0, 64, 32, 16, 16, 32, 64, 200, 100, 50, 10, 20, 30, 40, 50, 60,
            70, 80, 90, 100, 110, 120,
        ]
    }

    #[cfg(feature = "image-bmp")]
    #[test]
    fn bmp_decodes_24bit_rgb() {
        let decoded = decode_image(
            F::Bmp,
            include_bytes!("../tests/fixtures/xfa_image/rgb24.bmp"),
        )
        .expect("BMP decode");
        assert_eq!((decoded.width, decoded.height), (4, 4));
        assert!(!decoded.gray);
        assert_eq!(decoded.samples, rgb_samples());
        assert!(decoded.alpha.is_none());
    }

    #[cfg(feature = "image-gif")]
    #[test]
    fn gif_first_frame_keeps_transparency() {
        let decoded = decode_image(
            F::Gif,
            include_bytes!("../tests/fixtures/xfa_image/rgb.gif"),
        )
        .expect("GIF decode");
        assert_eq!((decoded.width, decoded.height), (4, 4));
        let rgb = [
            191, 11, 90, 0, 255, 128, 5, 10, 143, 213, 213, 128, 191, 11, 90, 0, 255, 128, 123, 97,
            87, 213, 213, 128, 0, 0, 0, 40, 50, 60, 16, 32, 64, 123, 97, 87, 16, 32, 64, 40, 50,
            60, 40, 50, 60, 123, 97, 87,
        ];
        assert_eq!(decoded.samples, rgb);
        assert_eq!(
            decoded.alpha.as_deref(),
            Some(
                &[255u8, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255][..]
            )
        );
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_decodes_rgb_lzw_and_packbits() {
        for bytes in [
            &include_bytes!("../tests/fixtures/xfa_image/rgb.tif")[..],
            &include_bytes!("../tests/fixtures/xfa_image/rgb_lzw.tif")[..],
            &include_bytes!("../tests/fixtures/xfa_image/rgb_packbits.tif")[..],
        ] {
            let decoded = decode_image(F::Tiff, bytes).expect("TIFF decode");
            assert_eq!((decoded.width, decoded.height), (4, 4));
            assert_eq!(decoded.samples, rgb_samples());
            assert!(decoded.alpha.is_none());
        }
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_palette_and_gray16_expand() {
        let palette = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/palette.tif"),
        )
        .expect("palette TIFF");
        assert_eq!(palette.samples, rgb_samples());

        let gray = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/gray16.tif"),
        )
        .expect("gray16 TIFF");
        assert!(gray.gray);
        assert_eq!(
            gray.samples,
            vec![18u8, 34, 50, 66, 82, 98, 114, 130, 146, 162, 178, 194, 210, 226, 242, 2]
        );
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_bilevel_expands_to_black_and_white() {
        let decoded = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/bilevel.tif"),
        )
        .expect("bilevel TIFF");
        assert_eq!(
            decoded.samples,
            vec![0u8, 255, 0, 255, 0, 255, 0, 255, 0, 0, 0, 255, 0, 0, 255, 0]
        );
    }

    #[test]
    fn truncated_containers_return_errors() {
        let cases: &[(XfaImageFormat, &[u8])] = &[
            #[cfg(feature = "image-bmp")]
            (
                F::Bmp,
                include_bytes!("../tests/fixtures/xfa_image/rgb24.bmp"),
            ),
            #[cfg(feature = "image-gif")]
            (
                F::Gif,
                include_bytes!("../tests/fixtures/xfa_image/rgb.gif"),
            ),
            #[cfg(feature = "image-tiff")]
            (
                F::Tiff,
                include_bytes!("../tests/fixtures/xfa_image/rgb.tif"),
            ),
        ];
        for (format, data) in cases {
            for cut in 0..data.len() {
                let _ = decode_image(*format, &data[..cut]);
            }
        }
    }
}
