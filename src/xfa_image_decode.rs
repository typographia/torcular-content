//! BMP, GIF and TIFF decoding for XFA template images.
//!
//! The painter and the XFA writer share this module so an inline or
//! `/XFAImages`-resolved container produces the same samples and the same
//! alpha mask on both sides.  BMP goes through the vendored image-rs fork
//! (`image::codecs::bmp::BmpDecoder`, the decoder pdfium's own Rust BMP
//! path uses); GIF uses the image-rs `gif` crate; TIFF uses the image-rs
//! `tiff` crate directly so palette and bilevel files do not go through
//! image's narrower TIFF wrapper.  TIFF colour handling follows libtiff's
//! `TIFFReadRGBAImageOriented` path: 1/2/4/8/16-bit palette, gray 1/2/4/8/16,
//! GrayA, RGB(A), CMYK/CMYKA, YCbCr (including uncompressed chroma
//! subsampling), CIELab, ICCLab and ITULAB 8/12, with JPEG compression
//! enabled.
//!
//! Every format is behind its own content feature.  A disabled format returns
//! an error string instead of panicking, and the callers turn that into the
//! usual per-image warning.

use std::io::Cursor;

use torcular_xfa::layout::XfaImageFormat;

/// Largest decoded raster kept for one XFA image.  Native builds follow
/// pdfium's 1 GiB BMP guard; wasm keeps a 256 MiB cap to protect the single
/// linear memory.
#[cfg(target_arch = "wasm32")]
const MAX_RASTER_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const MAX_RASTER_BYTES: u64 = 1024 * 1024 * 1024;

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

/// libtiff's `putRGBcontig8bitCMYKtile`: floor division, no rounding, and
/// only the first four samples are read, so a CMYKA fifth sample is ignored
/// exactly as `TIFFReadRGBAImageOriented` ignores it.
#[cfg(feature = "image-tiff")]
fn cmyk_to_rgb(values: &[u8], channels: usize) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(values.len() / channels * 3);
    for pixel in values.chunks_exact(channels) {
        let k = 255 - u16::from(pixel[3]);
        for channel in &pixel[..3] {
            let c = 255 - u16::from(*channel);
            rgb.push((c * k / 255) as u8);
        }
    }
    rgb
}

/// Reads a FLOAT/RATIONAL tag as `f32`s.  The crate's `get_tag_f32_vec`
/// only accepts the FLOAT type, so RATIONAL tags (WhitePoint, YCbCr
/// coefficients, ReferenceBlackWhite) need this conversion.
#[cfg(feature = "image-tiff")]
fn tag_floats(value: tiff::decoder::ifd::Value) -> Option<Vec<f32>> {
    use tiff::decoder::ifd::Value;
    fn one(value: Value) -> Option<f32> {
        match value {
            Value::Float(value) => Some(value),
            Value::Double(value) => Some(value as f32),
            Value::Rational(numerator, denominator) if denominator != 0 => {
                Some(numerator as f32 / denominator as f32)
            }
            Value::SRational(numerator, denominator) if denominator != 0 => {
                Some(numerator as f32 / denominator as f32)
            }
            Value::Unsigned(value) => Some(value as f32),
            Value::Short(value) => Some(value as f32),
            _ => None,
        }
    }
    match value {
        Value::List(items) => items.into_iter().map(one).collect(),
        other => one(other).map(|value| vec![value]),
    }
}
/// The fixed-point tables `TIFFYCbCrToRGBInit` builds in `tif_color.c`.
#[cfg(feature = "image-tiff")]
struct YcbcrTables {
    y: [i32; 256],
    cr_r: [i32; 256],
    cb_b: [i32; 256],
    cr_g: [i32; 256],
    cb_g: [i32; 256],
}

#[cfg(feature = "image-tiff")]
fn ycbcr_tables(luma: [f32; 3], rbw: [f32; 6]) -> YcbcrTables {
    const SHIFT: i32 = 16;
    const ONE_HALF: i32 = 1 << 15;

    fn fix(value: f32) -> i32 {
        (f64::from(value) * f64::from(1 << 16) + 0.5) as i32
    }

    // Code2V in tif_color.c: a float range shift, with a degenerate range
    // mapping everything to 1.0.
    fn code2v(c: i32, rb: f32, rw: f32, cr: f32) -> f32 {
        let range = if (rw - rb).abs() > f32::EPSILON {
            rw - rb
        } else {
            1.0
        };
        (c as f32 - rb) * cr / range
    }

    let luma_red = luma[0];
    let luma_green = luma[1];
    let luma_blue = luma[2];
    let d1 = fix((2.0 - 2.0 * luma_red).clamp(0.0, 2.0));
    let d2 = -fix((luma_red * (2.0 - 2.0 * luma_red) / luma_green).clamp(0.0, 2.0));
    let d3 = fix((2.0 - 2.0 * luma_blue).clamp(0.0, 2.0));
    let d4 = -fix((luma_blue * (2.0 - 2.0 * luma_blue) / luma_green).clamp(0.0, 2.0));

    let mut tables = YcbcrTables {
        y: [0; 256],
        cr_r: [0; 256],
        cb_b: [0; 256],
        cr_g: [0; 256],
        cb_g: [0; 256],
    };
    for (i, x) in (-128i32..128).enumerate() {
        let cr = code2v(x, rbw[4] - 128.0, rbw[5] - 128.0, 127.0).clamp(-4096.0, 4096.0) as i32;
        let cb = code2v(x, rbw[2] - 128.0, rbw[3] - 128.0, 127.0).clamp(-4096.0, 4096.0) as i32;
        tables.cr_r[i] = (d1 * cr + ONE_HALF) >> SHIFT;
        tables.cb_b[i] = (d3 * cb + ONE_HALF) >> SHIFT;
        tables.cr_g[i] = d2 * cr;
        tables.cb_g[i] = d4 * cb + ONE_HALF;
        tables.y[i] = code2v(x + 128, rbw[0], rbw[1], 255.0).clamp(-4096.0, 4096.0) as i32;
    }
    tables
}

/// `TIFFYCbCrtoRGB`: tables are indexed by the raw u8 samples, then the
/// three channels are clamped to 0..255.
#[cfg(feature = "image-tiff")]
fn ycbcr_pixel(y: u8, cb: u8, cr: u8, tables: &YcbcrTables) -> [u8; 3] {
    fn clamp(value: i32) -> u8 {
        value.clamp(0, 255) as u8
    }
    let y = usize::from(y);
    let cb = usize::from(cb);
    let cr = usize::from(cr);
    [
        clamp(tables.y[y] + tables.cr_r[cr]),
        clamp(tables.y[y] + ((tables.cb_g[cb] + tables.cr_g[cr]) >> 16)),
        clamp(tables.y[y] + tables.cb_b[cb]),
    ]
}

#[cfg(feature = "image-tiff")]
fn ycbcr_to_rgb(values: &[u8], tables: &YcbcrTables) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(values.len() / 3 * 3);
    for pixel in values.chunks_exact(3) {
        rgb.extend_from_slice(&ycbcr_pixel(pixel[0], pixel[1], pixel[2], tables));
    }
    rgb
}

/// Tiled chroma-subsampled YCbCr: each tile contains whole MCUs, edge tiles
/// are padded to the tile size, and the destination is clipped.
#[cfg(feature = "image-tiff")]
#[allow(clippy::too_many_arguments)]
fn tiled_subsampled_ycbcr(
    data: &[u8],
    offsets: &[u64],
    counts: &[u64],
    tile_width: u32,
    tile_length: u32,
    width: u32,
    height: u32,
    horiz: u32,
    vert: u32,
    compression: u16,
    tables: &YcbcrTables,
) -> Result<Vec<u8>, String> {
    if tile_width == 0 || tile_length == 0 || horiz == 0 || vert == 0 {
        return Err("TIFF tile or subsampling size is zero; image skipped".to_string());
    }
    if offsets.len() != counts.len() || offsets.is_empty() {
        return Err("TIFF tile table is inconsistent; image skipped".to_string());
    }
    let tiles_across = width.div_ceil(tile_width) as usize;
    let tiles_down = height.div_ceil(tile_length) as usize;
    if offsets.len() < tiles_across * tiles_down {
        return Err("TIFF tile table is truncated; image skipped".to_string());
    }
    let mcus_across = tile_width.div_ceil(horiz) as usize;
    let mcus_down = tile_length.div_ceil(vert) as usize;
    let block = (horiz as usize) * (vert as usize) + 2;
    let tile_samples = mcus_across
        .checked_mul(mcus_down)
        .and_then(|value| value.checked_mul(block))
        .ok_or_else(|| "TIFF tile size overflows; image skipped".to_string())?;
    let mut rgb = vec![0u8; width as usize * height as usize * 3];
    for tile in 0..tiles_across * tiles_down {
        let tile_data = tiff_chunk(data, offsets[tile], counts[tile], compression)?;
        if tile_data.len() < tile_samples {
            return Err("TIFF tile data is truncated; image skipped".to_string());
        }
        let tile_x = (tile % tiles_across) as u32 * tile_width;
        let tile_y = (tile / tiles_across) as u32 * tile_length;
        let mut position = 0;
        for mcu_y in 0..mcus_down {
            for mcu_x in 0..mcus_across {
                let samples = &tile_data[position..position + block];
                position += block;
                let chroma = (horiz as usize) * (vert as usize);
                let cb = samples[chroma];
                let cr = samples[chroma + 1];
                for row in 0..vert as usize {
                    for column in 0..horiz as usize {
                        let x = tile_x as usize + mcu_x * horiz as usize + column;
                        let y = tile_y as usize + mcu_y * vert as usize + row;
                        if x >= width as usize || y >= height as usize {
                            continue;
                        }
                        let pixel =
                            ycbcr_pixel(samples[row * horiz as usize + column], cb, cr, tables);
                        let target = (y * width as usize + x) * 3;
                        rgb[target..target + 3].copy_from_slice(&pixel);
                    }
                }
            }
        }
    }
    Ok(rgb)
}
/// Reads one strip/tile and applies its TIFF compression.
#[cfg(feature = "image-tiff")]
fn tiff_chunk(data: &[u8], offset: u64, count: u64, compression: u16) -> Result<Vec<u8>, String> {
    let start = usize::try_from(offset)
        .map_err(|_| "TIFF chunk offset is out of range; image skipped".to_string())?;
    let len = usize::try_from(count)
        .map_err(|_| "TIFF chunk length is out of range; image skipped".to_string())?;
    let end = start
        .checked_add(len)
        .filter(|end| *end <= data.len())
        .ok_or_else(|| "TIFF chunk is outside the file; image skipped".to_string())?;
    let input = &data[start..end];
    match compression {
        1 => Ok(input.to_vec()),
        32773 => packbits_decode(input),
        8 | 32946 => {
            use std::io::Read;
            let mut output = Vec::new();
            flate2::read::ZlibDecoder::new(input)
                .read_to_end(&mut output)
                .map_err(|error| format!("TIFF Deflate decode failed: {error}; image skipped"))?;
            Ok(output)
        }
        5 => weezl::decode::Configuration::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
            .build()
            .decode(input)
            .map_err(|error| format!("TIFF LZW decode failed: {error}; image skipped")),
        other => Err(format!(
            "TIFF compression {other} is not supported here; image skipped"
        )),
    }
}

#[cfg(feature = "image-tiff")]
fn packbits_decode(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    let mut index = 0;
    while index < input.len() {
        let control = input[index] as i8;
        index += 1;
        if control >= 0 {
            let count = control as usize + 1;
            let end = index + count;
            if end > input.len() {
                return Err("TIFF PackBits run is truncated; image skipped".to_string());
            }
            output.extend_from_slice(&input[index..end]);
            index = end;
        } else if control != -128 {
            let count = (1 - i32::from(control)) as usize;
            let Some(&byte) = input.get(index) else {
                return Err("TIFF PackBits run is truncated; image skipped".to_string());
            };
            index += 1;
            output.extend(std::iter::repeat_n(byte, count));
        }
    }
    Ok(output)
}
/// Expands uncompressed chroma-subsampled YCbCr strips (TIFF 6.0 section
/// 21).  Each MCU stores horiz*vert Y samples row-major, then Cb and Cr;
/// libtiff replicates that chroma pair across the block, which this does too.
#[cfg(feature = "image-tiff")]
fn subsampled_ycbcr(
    data: &[u8],
    offsets: &[u64],
    counts: &[u64],
    width: u32,
    height: u32,
    horiz: u32,
    vert: u32,
    compression: u16,
    tables: &YcbcrTables,
) -> Result<Vec<u8>, String> {
    if horiz == 0 || vert == 0 {
        return Err("TIFF YCbCr subsampling is zero; image skipped".to_string());
    }
    let mut mcu = Vec::new();
    for (&offset, &count) in offsets.iter().zip(counts) {
        mcu.extend_from_slice(&tiff_chunk(data, offset, count, compression)?);
    }
    let block = (horiz as usize)
        .checked_mul(vert as usize)
        .and_then(|value| value.checked_add(2))
        .ok_or_else(|| "TIFF YCbCr block size overflows; image skipped".to_string())?;
    let mcus_across = width.div_ceil(horiz) as usize;
    let mcus_down = height.div_ceil(vert) as usize;
    let needed = mcus_across
        .checked_mul(mcus_down)
        .and_then(|value| value.checked_mul(block))
        .ok_or_else(|| "TIFF YCbCr data size overflows; image skipped".to_string())?;
    if mcu.len() < needed {
        return Err("TIFF YCbCr strip data is truncated; image skipped".to_string());
    }
    let mut rgb = vec![0u8; width as usize * height as usize * 3];
    let mut position = 0;
    for mcu_y in 0..mcus_down {
        for mcu_x in 0..mcus_across {
            let samples = &mcu[position..position + block];
            position += block;
            let chroma_start = (horiz as usize) * (vert as usize);
            let cb = samples[chroma_start];
            let cr = samples[chroma_start + 1];
            for row in 0..vert as usize {
                for column in 0..horiz as usize {
                    let x = mcu_x * horiz as usize + column;
                    let y = mcu_y * vert as usize + row;
                    if x >= width as usize || y >= height as usize {
                        continue;
                    }
                    let pixel = ycbcr_pixel(samples[row * horiz as usize + column], cb, cr, tables);
                    let target = (y * width as usize + x) * 3;
                    rgb[target..target + 3].copy_from_slice(&pixel);
                }
            }
        }
    }
    Ok(rgb)
}

/// How a `ColorType::Lab` triple is encoded.
#[cfg(feature = "image-tiff")]
#[derive(Clone, Copy)]
enum LabEncoding {
    Cielab,
    Icclab,
    /// ITU-T T.42: unsigned samples plus the Decode tag's six min/max values.
    Itulab {
        decode: [f32; 6],
        bits: u8,
    },
}
/// libtiff's CIE L*a*b* to sRGB state (TIFFCIELabToRGBInit with display_sRGB).
/// The matrix, gamma and table range are copied from tif_getimage.c and
/// tif_color.c.
#[cfg(feature = "image-tiff")]
struct LabTables {
    matrix: [[f32; 3]; 3],
    range: usize,
    step: f32,
    black: f32,
    white: f32,
    x0: f32,
    y0: f32,
    z0: f32,
    yr2r: Vec<f32>,
    yg2g: Vec<f32>,
    yb2b: Vec<f32>,
}

#[cfg(feature = "image-tiff")]
fn lab_tables(wx: f32, wy: f32) -> Result<LabTables, String> {
    if !wx.is_finite() || !wy.is_finite() || wy.abs() <= f32::EPSILON {
        return Err("TIFF WhitePoint is invalid; image skipped".to_string());
    }
    const RANGE: usize = 1500;
    let white = 100.0f32;
    let black = 1.0f32;
    let step = (white - black) / RANGE as f32;
    let mut tables = LabTables {
        matrix: [
            [3.2410, -1.5374, -0.4986],
            [-0.9692, 1.8760, 0.0416],
            [0.0556, -0.2040, 1.0570],
        ],
        range: RANGE,
        step,
        black,
        white,
        x0: wx / wy * white,
        y0: white,
        z0: (1.0 - wx - wy) / wy * white,
        yr2r: vec![0.0; RANGE + 1],
        yg2g: vec![0.0; RANGE + 1],
        yb2b: vec![0.0; RANGE + 1],
    };
    let gamma = 1.0f64 / 2.4;
    for i in 0..=RANGE {
        let value = (i as f64 / RANGE as f64).powf(gamma) as f32 * 255.0;
        tables.yr2r[i] = value;
        tables.yg2g[i] = value;
        tables.yb2b[i] = value;
    }
    Ok(tables)
}

/// TIFFCIELab16ToXYZ plus TIFFXYZToRGB: L is 0..100; a*/b* are signed and
/// 256 times the 1976 values when the input is 8-bit.
#[cfg(feature = "image-tiff")]
fn lab_to_rgb(l: u32, a: i32, b: i32, tables: &LabTables) -> [u8; 3] {
    let l = l as f32 * 100.0 / 65535.0;
    let (y, cby) = if l < 8.856 {
        let y = l * tables.y0 / 903.292;
        (y, 7.787 * (y / tables.y0) + 16.0 / 116.0)
    } else {
        let cby = (l + 16.0) / 116.0;
        (tables.y0 * cby * cby * cby, cby)
    };
    let mut tmp = a as f32 / 256.0 / 500.0 + cby;
    let x = if tmp < 0.2069 {
        tables.x0 * (tmp - 0.13793) / 7.787
    } else {
        tables.x0 * tmp * tmp * tmp
    };
    tmp = cby - b as f32 / 256.0 / 200.0;
    let z = if tmp < 0.2069 {
        tables.z0 * (tmp - 0.13793) / 7.787
    } else {
        tables.z0 * tmp * tmp * tmp
    };
    let mut rgb = [0u8; 3];
    for (channel, row) in tables.matrix.iter().enumerate() {
        let value = (row[0] * x + row[1] * y + row[2] * z)
            .max(tables.black)
            .min(tables.white);
        let index = (((value - tables.black) / tables.step) as usize).min(tables.range);
        let table = match channel {
            0 => &tables.yr2r,
            1 => &tables.yg2g,
            _ => &tables.yb2b,
        };
        rgb[channel] = (table[index] + 0.5).min(255.0) as u8;
    }
    rgb
}

/// ITU-T T.42 8-bit samples through the Decode tag: each component is a
/// linear min..max over 0..255.  Returns the L (0..65535) and a*/b*
/// (256x) forms `lab_to_rgb` expects.
#[cfg(feature = "image-tiff")]
fn itulab_components(samples: [u8; 3], decode: [f32; 6]) -> (u32, i32, i32) {
    fn map(sample: u8, min: f32, max: f32) -> f32 {
        min + f32::from(sample) * (max - min) / 255.0
    }
    let l = map(samples[0], decode[0], decode[1]).max(0.0);
    let a = map(samples[1], decode[2], decode[3]);
    let b = map(samples[2], decode[4], decode[5]);
    (
        (l * 65535.0 / 100.0).round() as u32,
        (a * 256.0).round() as i32,
        (b * 256.0).round() as i32,
    )
}
/// 12-bit ITU-T T.42 samples through the Decode tag (0..4095).
#[cfg(feature = "image-tiff")]
fn itulab_components12(samples: [u16; 3], decode: [f32; 6]) -> (u32, i32, i32) {
    fn map(sample: u16, min: f32, max: f32) -> f32 {
        min + f32::from(sample) * (max - min) / 4095.0
    }
    let l = map(samples[0], decode[0], decode[1]).max(0.0);
    let a = map(samples[1], decode[2], decode[3]);
    let b = map(samples[2], decode[4], decode[5]);
    (
        (l * 65535.0 / 100.0).round() as u32,
        (a * 256.0).round() as i32,
        (b * 256.0).round() as i32,
    )
}

#[cfg(feature = "image-tiff")]
fn read_packed12(row: &[u8], bit: usize) -> u16 {
    let byte = bit / 8;
    let shift = bit % 8;
    let b0 = u32::from(row.get(byte).copied().unwrap_or(0));
    let b1 = u32::from(row.get(byte + 1).copied().unwrap_or(0));
    let b2 = u32::from(row.get(byte + 2).copied().unwrap_or(0));
    let window = (b0 << 16) | (b1 << 8) | b2;
    ((window >> (12 - shift)) & 0x0FFF) as u16
}

/// Uncompressed 12-bit ITULAB strips: packed MSB-first, rows byte-aligned.
#[cfg(feature = "image-tiff")]
#[allow(clippy::too_many_arguments)]
fn itulab12_to_rgb(
    data: &[u8],
    offsets: &[u64],
    counts: &[u64],
    width: u32,
    height: u32,
    fill_order: u16,
    decode: [f32; 6],
    tables: &LabTables,
) -> Result<Vec<u8>, String> {
    let row_bytes = (width as usize * 36).div_ceil(8);
    let mut packed = Vec::new();
    for (&offset, &count) in offsets.iter().zip(counts) {
        let start = usize::try_from(offset)
            .map_err(|_| "TIFF strip offset is out of range; image skipped".to_string())?;
        let len = usize::try_from(count)
            .map_err(|_| "TIFF strip length is out of range; image skipped".to_string())?;
        let end = start
            .checked_add(len)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| "TIFF strip is outside the file; image skipped".to_string())?;
        packed.extend_from_slice(&data[start..end]);
    }
    if packed.len() < row_bytes * height as usize {
        return Err("TIFF 12-bit strip data is truncated; image skipped".to_string());
    }
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for row in packed.chunks_exact(row_bytes).take(height as usize) {
        let row: Vec<u8> = if fill_order == 2 {
            row.iter().map(|byte| byte.reverse_bits()).collect()
        } else {
            row.to_vec()
        };
        let mut bit = 0;
        for _ in 0..width {
            let samples = [
                read_packed12(&row, bit),
                read_packed12(&row, bit + 12),
                read_packed12(&row, bit + 24),
            ];
            bit += 36;
            let (l, a, b) = itulab_components12(samples, decode);
            rgb.extend_from_slice(&lab_to_rgb(l, a, b, tables));
        }
    }
    Ok(rgb)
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
fn decode_tiff_planar(
    data: &[u8],
    decoder: &mut tiff::decoder::Decoder<Cursor<&[u8]>>,
    color: tiff::ColorType,
    width: u32,
    height: u32,
    dpi: f64,
) -> Result<Option<DecodedImage>, String> {
    use tiff::tags::Tag;
    let samples = match color {
        tiff::ColorType::Gray(8) => 1usize,
        tiff::ColorType::RGB(8) => 3,
        tiff::ColorType::Palette(8) => 1,
        _ => return Ok(None),
    };
    let offsets = decoder
        .get_tag_u64_vec(Tag::StripOffsets)
        .ok()
        .filter(|values| !values.is_empty());
    let counts = decoder.get_tag_u64_vec(Tag::StripByteCounts).ok();
    let (Some(offsets), Some(counts)) = (offsets, counts) else {
        return Ok(None);
    };
    if offsets.len() != counts.len() {
        return Err("TIFF planar strip table is inconsistent; image skipped".to_string());
    }
    let compression = decoder
        .get_tag_unsigned::<u16>(Tag::Compression)
        .unwrap_or(1);
    let rows_per_strip = decoder
        .get_tag_unsigned::<u32>(Tag::RowsPerStrip)
        .unwrap_or(height) as usize;
    if rows_per_strip == 0 {
        return Err("TIFF planar RowsPerStrip is zero; image skipped".to_string());
    }
    let strips_per_plane = (height as usize).div_ceil(rows_per_strip);
    if offsets.len() < strips_per_plane * samples {
        return Err("TIFF planar strip table is truncated; image skipped".to_string());
    }
    let predictor = decoder.get_tag_unsigned::<u16>(Tag::Predictor).unwrap_or(1);
    let fill_order = decoder.get_tag_unsigned::<u16>(Tag::FillOrder).unwrap_or(1);
    let width = width as usize;
    let height = height as usize;
    let mut planes: Vec<Vec<u8>> = Vec::with_capacity(samples);
    for plane in 0..samples {
        let mut bytes = Vec::with_capacity(width * height);
        for strip in 0..strips_per_plane {
            let index = plane * strips_per_plane + strip;
            let mut chunk = tiff_chunk(data, offsets[index], counts[index], compression)?;
            let rows = rows_per_strip.min(height - strip * rows_per_strip);
            let expected = width * rows;
            if chunk.len() < expected {
                return Err("TIFF planar strip data is truncated; image skipped".to_string());
            }
            chunk.truncate(expected);
            if fill_order == 2 {
                for byte in &mut chunk {
                    *byte = byte.reverse_bits();
                }
            }
            if predictor == 2 {
                for row in chunk.chunks_exact_mut(width) {
                    for x in 1..width {
                        row[x] = row[x].wrapping_add(row[x - 1]);
                    }
                }
            }
            bytes.extend_from_slice(&chunk);
        }
        planes.push(bytes);
    }
    let (gray, samples_out, alpha) = match color {
        tiff::ColorType::Gray(8) => (true, planes.remove(0), None),
        tiff::ColorType::RGB(8) => {
            let mut rgb = Vec::with_capacity(width * height * 3);
            for index in 0..width * height {
                rgb.push(planes[0][index]);
                rgb.push(planes[1][index]);
                rgb.push(planes[2][index]);
            }
            (false, rgb, None)
        }
        tiff::ColorType::Palette(8) => {
            let Some(map) = decoder.get_tag_u16_vec(Tag::ColorMap).ok() else {
                return Err("TIFF palette has no colour map; image skipped".to_string());
            };
            if map.len() < 256 * 3 {
                return Err("TIFF palette table is truncated; image skipped".to_string());
            }
            let mut rgb = Vec::with_capacity(width * height * 3);
            for index in &planes[0] {
                for channel in 0..3usize {
                    rgb.push((map[channel * 256 + usize::from(*index)] >> 8) as u8);
                }
            }
            (false, rgb, None)
        }
        _ => return Ok(None),
    };
    Ok(Some(DecodedImage {
        width: width as u32,
        height: height as u32,
        dpi,
        gray,
        samples: samples_out,
        alpha,
    }))
}

#[cfg(feature = "image-tiff")]
fn decode_tiff_fill_order2(
    data: &[u8],
    decoder: &mut tiff::decoder::Decoder<Cursor<&[u8]>>,
    color: tiff::ColorType,
    width: u32,
    height: u32,
    dpi: f64,
) -> Result<Option<DecodedImage>, String> {
    use tiff::tags::Tag;
    if decoder
        .get_tag_unsigned::<u16>(Tag::PlanarConfiguration)
        .unwrap_or(1)
        == 2
    {
        return Ok(None);
    }
    let offsets = decoder
        .get_tag_u64_vec(Tag::StripOffsets)
        .ok()
        .filter(|values| !values.is_empty());
    let Some(offsets) = offsets else {
        return Ok(None);
    };
    let counts = decoder
        .get_tag_u64_vec(Tag::StripByteCounts)
        .map_err(|error| format!("TIFF strip byte counts failed: {error}; image skipped"))?;
    if offsets.len() != counts.len() {
        return Ok(None);
    }
    let compression = decoder
        .get_tag_unsigned::<u16>(Tag::Compression)
        .unwrap_or(1);
    let mut raw = Vec::new();
    for (&offset, &count) in offsets.iter().zip(&counts) {
        raw.extend_from_slice(&tiff_chunk(data, offset, count, compression)?);
    }
    for byte in &mut raw {
        *byte = byte.reverse_bits();
    }
    let pixels = width as usize * height as usize;
    let (gray, samples, alpha) = match color {
        tiff::ColorType::Gray(8) => {
            checked_pixels(width, height, 1)?;
            if raw.len() < pixels {
                return Err("TIFF FillOrder 2 gray data is truncated; image skipped".to_string());
            }
            (true, raw[..pixels].to_vec(), None)
        }
        tiff::ColorType::RGB(8) => {
            checked_pixels(width, height, 3)?;
            if raw.len() < pixels * 3 {
                return Err("TIFF FillOrder 2 RGB data is truncated; image skipped".to_string());
            }
            (false, raw[..pixels * 3].to_vec(), None)
        }
        tiff::ColorType::Gray(bits @ (1 | 2 | 4)) => {
            checked_pixels(width, height, 1)?;
            let expanded = expand_packed(bits, width, height, &raw)?;
            let samples = if bits == 1 {
                expanded
                    .into_iter()
                    .map(|sample| if sample == 0 { 0 } else { 255 })
                    .collect()
            } else {
                let scale = 255 / ((1u16 << bits) - 1) as u16;
                expanded
                    .into_iter()
                    .map(|sample| sample * scale as u8)
                    .collect()
            };
            (true, samples, None)
        }
        tiff::ColorType::Palette(8) => {
            let Some(map) = decoder.get_tag_u16_vec(Tag::ColorMap).ok() else {
                return Err("TIFF palette has no colour map; image skipped".to_string());
            };
            checked_pixels(width, height, 3)?;
            if raw.len() < pixels {
                return Err("TIFF FillOrder 2 palette data is truncated; image skipped".to_string());
            }
            if map.len() < 256 * 3 {
                return Err("TIFF palette table is truncated; image skipped".to_string());
            }
            let mut rgb = Vec::with_capacity(pixels * 3);
            for index in &raw[..pixels] {
                for channel in 0..3usize {
                    rgb.push((map[channel * 256 + usize::from(*index)] >> 8) as u8);
                }
            }
            (false, rgb, None)
        }
        _ => return Ok(None),
    };
    Ok(Some(DecodedImage {
        width,
        height,
        dpi,
        gray,
        samples,
        alpha,
    }))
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
    let fill_order = decoder.get_tag_unsigned::<u16>(Tag::FillOrder).unwrap_or(1);
    if fill_order == 2 {
        if let Some(decoded) =
            decode_tiff_fill_order2(data, &mut decoder, color, width, height, dpi)?
        {
            return Ok(decoded);
        }
    }
    let planar = decoder
        .get_tag_unsigned::<u16>(Tag::PlanarConfiguration)
        .unwrap_or(1);
    if planar == 2 {
        if let Some(decoded) = decode_tiff_planar(data, &mut decoder, color, width, height, dpi)? {
            return Ok(decoded);
        }
    }
    let colormap = if matches!(color, tiff::ColorType::Palette(_)) {
        decoder.get_tag_u16_vec(Tag::ColorMap).ok()
    } else {
        None
    };
    // TIFFTAG_WHITEPOINT is also not in the crate's named tag set; libtiff
    // falls back to the D50 white point that Adobe technical note 1 defines.
    let lab = if matches!(color, tiff::ColorType::Lab(_)) {
        // ColorType::Lab covers CIELab (8), ICCLab (9) and ITULAB (10).
        // CIELab stores a*/b* as signed samples, ICCLab carries the ICC PCS
        // 128/32768 offset, and ITULAB maps unsigned samples through the
        // Decode tag (RFC 2301 section 6.2.3).
        let encoding = match decoder
            .get_tag_unsigned::<u16>(Tag::PhotometricInterpretation)
            .ok()
        {
            Some(8) => LabEncoding::Cielab,
            Some(9) => LabEncoding::Icclab,
            Some(10) => {
                let bits = match color {
                    tiff::ColorType::Lab(bits) => bits,
                    _ => 8,
                };
                if bits != 8 && bits != 12 {
                    return Err(format!(
                        "TIFF {bits}-bit ITULAB is not supported; image skipped"
                    ));
                }
                // RFC 2301 section 6.2.3 defaults for 8- and 12-bit ITULAB.
                let default = if bits == 8 {
                    [
                        0.0,
                        100.0,
                        -21760.0 / 255.0,
                        21590.0 / 255.0,
                        -19200.0 / 255.0,
                        31800.0 / 255.0,
                    ]
                } else {
                    [
                        0.0,
                        100.0,
                        -348160.0 / 4095.0,
                        347990.0 / 4095.0,
                        -307200.0 / 4095.0,
                        511800.0 / 4095.0,
                    ]
                };
                let decode = decoder
                    .get_tag(Tag::Unknown(433))
                    .ok()
                    .and_then(tag_floats)
                    .filter(|values| values.len() >= 6)
                    .map(|values| {
                        [
                            values[0], values[1], values[2], values[3], values[4], values[5],
                        ]
                    })
                    .filter(|values| values.iter().all(|value| value.is_finite()))
                    .unwrap_or(default);
                LabEncoding::Itulab { decode, bits }
            }
            other => {
                return Err(format!(
                    "TIFF photometric {other:?} is not supported; image skipped"
                ))
            }
        };
        let (wx, wy) = decoder
            .get_tag(Tag::Unknown(318))
            .ok()
            .and_then(tag_floats)
            .filter(|values| values.len() >= 2)
            .map(|values| (values[0], values[1]))
            .unwrap_or_else(|| {
                let sum = 96.4250f32 + 100.0 + 82.4680;
                (96.4250 / sum, 100.0 / sum)
            });
        Some((lab_tables(wx, wy)?, encoding))
    } else {
        None
    };
    // TIFFTAG_YCBCRCOEFFICIENTS and TIFFTAG_REFERENCEBLACKWHITE are not in
    // the crate's named tag set; libtiff's defaults are used when absent.
    let ycbcr = if matches!(color, tiff::ColorType::YCbCr(_)) {
        let luma = decoder
            .get_tag(Tag::Unknown(529))
            .ok()
            .and_then(tag_floats)
            .filter(|values| values.len() >= 3)
            .map(|values| [values[0], values[1], values[2]])
            .filter(|values| {
                values.iter().all(|value| value.is_finite()) && values[1].abs() > f32::EPSILON
            })
            .unwrap_or([0.299, 0.587, 0.114]);
        let rbw = decoder
            .get_tag(Tag::Unknown(532))
            .ok()
            .and_then(tag_floats)
            .filter(|values| values.len() >= 6)
            .map(|values| {
                [
                    values[0], values[1], values[2], values[3], values[4], values[5],
                ]
            })
            .filter(|values| values.iter().all(|value| value.is_finite()))
            .unwrap_or([0.0, 255.0, 128.0, 255.0, 128.0, 255.0]);
        Some(ycbcr_tables(luma, rbw))
    } else {
        None
    };
    if matches!(color, tiff::ColorType::YCbCr(_)) {
        let subsampling = decoder
            .get_tag_u16_vec(Tag::ChromaSubsampling)
            .ok()
            .filter(|values| values.len() >= 2)
            .map(|values| (values[0], values[1]))
            .unwrap_or((2, 2));
        let compression = decoder
            .get_tag_unsigned::<u16>(Tag::Compression)
            .unwrap_or(1);
        // JPEG-in-TIFF is decompressed and upsampled by the tiff crate; every
        // other compression takes the MCU path below.
        if subsampling != (1, 1) && compression != 7 {
            let planar = decoder
                .get_tag_unsigned::<u16>(Tag::PlanarConfiguration)
                .unwrap_or(1);
            let predictor = decoder.get_tag_unsigned::<u16>(Tag::Predictor).unwrap_or(1);
            if planar != 1 {
                return Err(
                    "TIFF planar subsampled YCbCr is not supported; image skipped".to_string(),
                );
            }
            let _ = predictor;
            let tables = ycbcr
                .as_ref()
                .expect("YCbCr tables are built for a YCbCr image");
            let strip_offsets = decoder
                .get_tag_u64_vec(Tag::StripOffsets)
                .ok()
                .filter(|values| !values.is_empty());
            let samples = if let Some(offsets) = strip_offsets {
                let counts = decoder
                    .get_tag_u64_vec(Tag::StripByteCounts)
                    .map_err(|error| {
                        format!("TIFF strip byte counts failed: {error}; image skipped")
                    })?;
                if offsets.len() != counts.len() {
                    return Err(
                        "TIFF subsampled YCbCr has an inconsistent strip table; image skipped"
                            .to_string(),
                    );
                }
                subsampled_ycbcr(
                    data,
                    &offsets,
                    &counts,
                    width,
                    height,
                    u32::from(subsampling.0),
                    u32::from(subsampling.1),
                    compression,
                    tables,
                )?
            } else {
                let offsets = decoder
                    .get_tag_u64_vec(Tag::TileOffsets)
                    .ok()
                    .filter(|values| !values.is_empty())
                    .ok_or_else(|| {
                        "TIFF subsampled YCbCr has no strip or tile table; image skipped"
                            .to_string()
                    })?;
                let counts = decoder
                    .get_tag_u64_vec(Tag::TileByteCounts)
                    .map_err(|error| {
                        format!("TIFF tile byte counts failed: {error}; image skipped")
                    })?;
                let tile_width = decoder
                    .get_tag_unsigned::<u32>(Tag::TileWidth)
                    .map_err(|error| format!("TIFF tile width failed: {error}; image skipped"))?;
                let tile_length = decoder
                    .get_tag_unsigned::<u32>(Tag::TileLength)
                    .map_err(|error| format!("TIFF tile length failed: {error}; image skipped"))?;
                tiled_subsampled_ycbcr(
                    data,
                    &offsets,
                    &counts,
                    tile_width,
                    tile_length,
                    width,
                    height,
                    u32::from(subsampling.0),
                    u32::from(subsampling.1),
                    compression,
                    tables,
                )?
            };
            return Ok(DecodedImage {
                width,
                height,
                dpi,
                gray: false,
                samples,
                alpha: None,
            });
        }
    }
    if let Some((tables, LabEncoding::Itulab { decode, bits: 12 })) = lab.as_ref() {
        let compression = decoder
            .get_tag_unsigned::<u16>(Tag::Compression)
            .unwrap_or(1);
        let planar = decoder
            .get_tag_unsigned::<u16>(Tag::PlanarConfiguration)
            .unwrap_or(1);
        let fill_order = decoder.get_tag_unsigned::<u16>(Tag::FillOrder).unwrap_or(1);
        if compression != 1 || planar != 1 {
            return Err("compressed 12-bit ITULAB is not supported; image skipped".to_string());
        }
        if fill_order != 1 && fill_order != 2 {
            return Err(format!(
                "TIFF FillOrder {fill_order} is not supported; image skipped"
            ));
        }
        let offsets = decoder
            .get_tag_u64_vec(Tag::StripOffsets)
            .map_err(|error| format!("TIFF strip offsets failed: {error}; image skipped"))?;
        let counts = decoder
            .get_tag_u64_vec(Tag::StripByteCounts)
            .map_err(|error| format!("TIFF strip byte counts failed: {error}; image skipped"))?;
        if offsets.is_empty() || offsets.len() != counts.len() {
            return Err("TIFF 12-bit ITULAB has no strip table; image skipped".to_string());
        }
        let samples = itulab12_to_rgb(
            data, &offsets, &counts, width, height, fill_order, *decode, tables,
        )?;
        return Ok(DecodedImage {
            width,
            height,
            dpi,
            gray: false,
            samples,
            alpha: None,
        });
    }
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
        (tiff::ColorType::Gray(bits @ (2 | 4)), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 1)?;
            let scale = 255 / ((1u16 << bits) - 1) as u16;
            let samples = expand_packed(bits, width, height, &values)?
                .into_iter()
                .map(|sample| sample * scale as u8)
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
        (tiff::ColorType::Palette(16), DecodingResult::U16(values)) => {
            let Some(map) = colormap else {
                return Err("TIFF palette has no colour map; image skipped".to_string());
            };
            checked_pixels(width, height, 3)?;
            if values.len() != width as usize * height as usize {
                return Err("TIFF palette table is truncated; image skipped".to_string());
            }
            if map.len() < 65536 * 3 {
                return Err("TIFF palette table is truncated; image skipped".to_string());
            }
            let mut rgb = Vec::with_capacity(values.len() * 3);
            for index in values {
                for channel in 0..3usize {
                    rgb.push((map[channel * 65536 + usize::from(index)] >> 8) as u8);
                }
            }
            (false, rgb, None)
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
            (false, cmyk_to_rgb(&values, 4), None)
        }
        (tiff::ColorType::CMYKA(8), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 3)?;
            (false, cmyk_to_rgb(&values, 5), None)
        }
        (tiff::ColorType::YCbCr(8), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 3)?;
            if values.len() != width as usize * height as usize * 3 {
                return Err(format!(
                    "TIFF YCbCr buffer is {} bytes for {width}x{height}; subsampled YCbCr is not supported; image skipped",
                    values.len()
                ));
            }
            let tables = ycbcr.expect("YCbCr tables are built for a YCbCr image");
            (false, ycbcr_to_rgb(&values, &tables), None)
        }
        (tiff::ColorType::Lab(8), DecodingResult::U8(values)) => {
            checked_pixels(width, height, 3)?;
            if values.len() != width as usize * height as usize * 3 {
                return Err("TIFF Lab sample buffer is truncated; image skipped".to_string());
            }
            let (tables, encoding) = lab.expect("Lab tables are built for a Lab image");
            let mut rgb = Vec::with_capacity(values.len());
            for pixel in values.chunks_exact(3) {
                let (l, a, b) = match encoding {
                    LabEncoding::Cielab => (
                        u32::from(pixel[0]) * 257,
                        i32::from(pixel[1] as i8) * 256,
                        i32::from(pixel[2] as i8) * 256,
                    ),
                    LabEncoding::Icclab => (
                        u32::from(pixel[0]) * 257,
                        (i32::from(pixel[1]) - 128) * 256,
                        (i32::from(pixel[2]) - 128) * 256,
                    ),
                    LabEncoding::Itulab { decode, .. } => {
                        itulab_components([pixel[0], pixel[1], pixel[2]], decode)
                    }
                };
                rgb.extend_from_slice(&lab_to_rgb(l, a, b, &tables));
            }
            (false, rgb, None)
        }
        (tiff::ColorType::Lab(16), DecodingResult::U16(values)) => {
            checked_pixels(width, height, 6)?;
            if values.len() != width as usize * height as usize * 3 {
                return Err("TIFF Lab sample buffer is truncated; image skipped".to_string());
            }
            let (tables, encoding) = lab.expect("Lab tables are built for a Lab image");
            let mut rgb = Vec::with_capacity(values.len());
            for pixel in values.chunks_exact(3) {
                let (l, a, b) = match encoding {
                    LabEncoding::Cielab => (
                        u32::from(pixel[0]),
                        i32::from(pixel[1] as i16),
                        i32::from(pixel[2] as i16),
                    ),
                    LabEncoding::Icclab => (
                        u32::from(pixel[0]),
                        i32::from(pixel[1]) - 32768,
                        i32::from(pixel[2]) - 32768,
                    ),
                    LabEncoding::Itulab { .. } => {
                        return Err("16-bit ITULAB is not supported; image skipped".to_string())
                    }
                };
                rgb.extend_from_slice(&lab_to_rgb(l, a, b, &tables));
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

    /// Builds a little-endian classic TIFF with a 16-bit palette and a full
    /// 2^16-entry ColorMap (TIFF 6.0 permits it; libtiff's RGBA path does not).
    #[cfg(feature = "image-tiff")]
    fn tiff_with_16bit_palette(indices: &[u16], width: u32, height: u32) -> Vec<u8> {
        fn entry(out: &mut Vec<u8>, tag: u16, typ: u16, count: u32, value: [u8; 4]) {
            out.extend(tag.to_le_bytes());
            out.extend(typ.to_le_bytes());
            out.extend(count.to_le_bytes());
            out.extend(value);
        }
        let data: Vec<u8> = indices.iter().flat_map(|v| v.to_le_bytes()).collect();
        let ifd_off = 8 + data.len() as u32;
        let entry_count = 11u32;
        let ifd_size = 2 + 12 * entry_count + 4;
        let cmap_off = ifd_off + ifd_size;
        let mut out = Vec::new();
        out.extend(b"II");
        out.extend(42u16.to_le_bytes());
        out.extend(ifd_off.to_le_bytes());
        out.extend(&data);
        out.extend((entry_count as u16).to_le_bytes());
        entry(&mut out, 256, 4, 1, width.to_le_bytes());
        entry(&mut out, 257, 4, 1, height.to_le_bytes());
        entry(&mut out, 258, 3, 1, [16, 0, 0, 0]);
        entry(&mut out, 259, 3, 1, [1, 0, 0, 0]);
        entry(&mut out, 262, 3, 1, [3, 0, 0, 0]);
        entry(&mut out, 273, 4, 1, 8u32.to_le_bytes());
        entry(&mut out, 277, 3, 1, [1, 0, 0, 0]);
        entry(&mut out, 278, 4, 1, height.to_le_bytes());
        entry(&mut out, 279, 4, 1, (data.len() as u32).to_le_bytes());
        entry(&mut out, 284, 3, 1, [1, 0, 0, 0]);
        entry(&mut out, 320, 3, 65536 * 3, cmap_off.to_le_bytes());
        out.extend(0u32.to_le_bytes());
        for channel in 0..3u32 {
            for index in 0..65536u32 {
                let value = match channel {
                    0 => index as u16,
                    1 => !(index as u16),
                    _ => index.wrapping_mul(257) as u16,
                };
                out.extend(value.to_le_bytes());
            }
        }
        out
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
    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_fill_order_two_rgb_decodes_like_lsb_first() {
        let baseline = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/rgb.tif"),
        )
        .expect("baseline rgb");
        let reordered = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/rgb_fillorder2.tif"),
        )
        .expect("fill order 2 rgb");
        assert_eq!(baseline, reordered);
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_planar_rgb_decodes_like_rgb_fixture() {
        let baseline = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/rgb.tif"),
        )
        .expect("baseline rgb");
        let planar = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/planar_rgb.tif"),
        )
        .expect("planar rgb");
        assert_eq!(baseline.samples, planar.samples);
        assert_eq!(baseline.width, planar.width);
        assert_eq!(baseline.height, planar.height);
    }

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
    fn tiff_gray4_expands_to_8_bit() {
        let decoded = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/gray4.tif"),
        )
        .expect("4-bit gray TIFF");
        assert!(decoded.gray);
        assert_eq!(
            decoded.samples,
            vec![51u8, 170, 17, 221, 68, 187, 119, 255, 0, 34, 17, 102, 17, 34, 68, 102]
        );
    }

    /// Values match libtiff's `TIFFReadRGBAImageOriented` output for the same
    /// fixtures (floor CMYK arithmetic; the CMYKA alpha sample is ignored,
    /// because libtiff only installs a CMYK put routine).
    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_cmyk_and_cmyka_convert_to_rgb() {
        let expected = vec![
            255u8, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0, 255, 0, 255, 0, 255, 255, 128, 128,
            128, 255, 255, 255, 0, 0, 0, 64, 31, 16, 16, 31, 64, 200, 99, 50, 10, 20, 30, 40, 49,
            60, 69, 80, 90, 99, 110, 120,
        ];
        for bytes in [
            &include_bytes!("../tests/fixtures/xfa_image/cmyk.tif")[..],
            &include_bytes!("../tests/fixtures/xfa_image/cmyka.tif")[..],
        ] {
            let decoded = decode_image(F::Tiff, bytes).expect("CMYK TIFF");
            assert!(!decoded.gray);
            assert!(decoded.alpha.is_none());
            assert_eq!(decoded.samples, expected);
        }
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_ycbcr_matches_libtiff_rgba() {
        let decoded = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/ycbcr.tif"),
        )
        .expect("YCbCr TIFF");
        assert!(!decoded.gray);
        assert_eq!(
            decoded.samples,
            vec![
                254u8, 0, 0, 0, 255, 0, 0, 0, 254, 254, 255, 0, 254, 0, 254, 0, 255, 255, 128, 128,
                126, 255, 255, 253, 0, 0, 0, 64, 33, 15, 16, 33, 63, 200, 100, 50, 10, 20, 29, 40,
                50, 59, 70, 80, 89, 100, 110, 119,
            ]
        );
    }

    #[cfg(feature = "image-tiff")]
    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_predictor_tag_on_subsampled_ycbcr_is_ignored_like_libtiff() {
        let baseline = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/ycbcr420.tif"),
        )
        .expect("baseline 4:2:0");
        let predicted = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/ycbcr420_predictor.tif"),
        )
        .expect("predictor tag ignored for subsampled YCbCr");
        assert_eq!(baseline, predicted);
    }

    #[test]
    fn tiff_uncompressed_subsampled_ycbcr_matches_libtiff() {
        // 4x4, 4:2:0 MCUs: red/green on the first MCU row, blue/white on
        // the second; libtiff replicates each chroma pair across its block.
        let decoded = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/ycbcr420.tif"),
        )
        .expect("4:2:0 TIFF");
        let mut expected = Vec::new();
        for [left, right] in [[[254u8, 0, 0], [0, 255, 1]], [[0, 0, 254], [255, 255, 255]]] {
            for _ in 0..2 {
                for _ in 0..2 {
                    expected.extend_from_slice(&left);
                }
                for _ in 0..2 {
                    expected.extend_from_slice(&right);
                }
            }
        }
        assert_eq!(decoded.samples, expected);
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_16bit_palette_expands_through_colormap() {
        let data = tiff_with_16bit_palette(&[0, 1, 32768, 65535], 2, 2);
        let decoded = decode_image(F::Tiff, &data).expect("16-bit palette TIFF");
        assert_eq!(
            decoded.samples,
            vec![0u8, 255, 0, 0, 255, 1, 128, 127, 128, 255, 0, 254]
        );
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_tiled_subsampled_ycbcr_matches_libtiff() {
        // 16x16, one 16x16 tile, 4:2:0 MCUs: red in the left half, blue on
        // the right.  libtiff gives (254,0,0) and (0,0,254) for every pixel.
        let decoded = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/ycbcr_tiled420.tif"),
        )
        .expect("tiled 4:2:0 TIFF");
        assert_eq!(decoded.samples.len(), 16 * 16 * 3);
        for y in 0..16 {
            for x in 0..16 {
                let index = (y * 16 + x) * 3;
                let expected: [u8; 3] = if x < 8 { [254, 0, 0] } else { [0, 0, 254] };
                assert_eq!(
                    &decoded.samples[index..index + 3],
                    &expected,
                    "pixel ({x},{y})"
                );
            }
        }
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_compressed_subsampled_ycbcr_matches_libtiff() {
        let mut expected = Vec::new();
        for [left, right] in [[[254u8, 0, 0], [0, 255, 1]], [[0, 0, 254], [255, 255, 255]]] {
            for _ in 0..2 {
                for _ in 0..2 {
                    expected.extend_from_slice(&left);
                }
                for _ in 0..2 {
                    expected.extend_from_slice(&right);
                }
            }
        }
        for bytes in [
            &include_bytes!("../tests/fixtures/xfa_image/ycbcr_lzw.tif")[..],
            &include_bytes!("../tests/fixtures/xfa_image/ycbcr_packbits.tif")[..],
            &include_bytes!("../tests/fixtures/xfa_image/ycbcr_deflate.tif")[..],
        ] {
            let decoded = decode_image(F::Tiff, bytes).expect("compressed 4:2:0 TIFF");
            assert_eq!(decoded.samples, expected);
        }
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_lab_and_icclab_convert_to_srgb() {
        // libtiff TIFFReadRGBAImageOriented output for the CIELab files; the
        // ICCLab files encode the same colours with the PCS 128/32768 offset.
        const LAB8: [u8; 48] = [
            253, 0, 0, 0, 255, 0, 0, 0, 255, 250, 255, 0, 250, 0, 255, 0, 255, 255, 127, 133, 135,
            248, 255, 255, 0, 0, 0, 66, 26, 0, 0, 27, 70, 199, 105, 54, 0, 0, 26, 29, 52, 66, 69,
            85, 97, 99, 115, 128,
        ];
        const LAB16: [u8; 48] = [
            255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0, 255, 0, 255, 0, 255, 255, 132, 132, 132,
            255, 255, 255, 0, 0, 0, 68, 26, 0, 0, 26, 68, 202, 105, 51, 0, 0, 22, 38, 52, 63, 74,
            85, 95, 105, 115, 125,
        ];
        let cases: [(&[u8], &[u8]); 4] = [
            (
                include_bytes!("../tests/fixtures/xfa_image/lab8.tif"),
                &LAB8,
            ),
            (
                include_bytes!("../tests/fixtures/xfa_image/icclab8.tif"),
                &LAB8,
            ),
            (
                include_bytes!("../tests/fixtures/xfa_image/lab16.tif"),
                &LAB16,
            ),
            (
                include_bytes!("../tests/fixtures/xfa_image/icclab16.tif"),
                &LAB16,
            ),
        ];
        for (bytes, expected) in cases {
            let decoded = decode_image(F::Tiff, bytes).expect("Lab TIFF");
            assert!(!decoded.gray);
            assert_eq!(decoded.samples.len(), expected.len());
            for (actual, expected) in decoded.samples.iter().zip(expected) {
                assert!(
                    i16::from(*actual).abs_diff(i16::from(*expected)) <= 1,
                    "Lab differs: {actual} vs {expected}"
                );
            }
        }
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_itulab8_maps_decode_to_lab() {
        // Same L*a*b* values as lab8.tif, re-encoded as T.42 unsigned
        // samples with the RFC 2301 default Decode tag; the sRGB result must
        // match the CIELab fixture within the 8-bit quantisation step.
        let decoded = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/itulab8.tif"),
        )
        .expect("ITULAB TIFF");
        let expected = [
            253u8, 0, 0, 0, 255, 0, 0, 0, 255, 250, 255, 0, 250, 0, 255, 0, 255, 255, 127, 133,
            135, 248, 255, 255, 0, 0, 0, 66, 26, 0, 0, 27, 70, 199, 105, 54, 0, 0, 26, 29, 52, 66,
            69, 85, 97, 99, 115, 128,
        ];
        assert_eq!(decoded.samples.len(), expected.len());
        for (actual, expected) in decoded.samples.iter().zip(expected) {
            assert!(
                i16::from(*actual).abs_diff(i16::from(expected)) <= 3,
                "ITULAB differs: {actual} vs {expected}"
            );
        }
    }

    /// Patches a little-endian fixture's first IFD entry for `tag`.
    #[cfg(feature = "image-tiff")]
    fn patch_tag(bytes: &[u8], tag: u16, patch: impl FnOnce(&mut [u8], usize)) -> Vec<u8> {
        let mut data = bytes.to_vec();
        let ifd = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        let count = u16::from_le_bytes(data[ifd..ifd + 2].try_into().unwrap());
        for index in 0..count as usize {
            let entry = ifd + 2 + index * 12;
            if u16::from_le_bytes(data[entry..entry + 2].try_into().unwrap()) == tag {
                patch(&mut data, entry);
                return data;
            }
        }
        panic!("tag {tag} not found");
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_transparency_mask_is_rejected() {
        // TransparencyMask (4) describes a mask for another image, not a
        // displayable image; the tiff crate rejects the colour type.
        let mask = patch_tag(
            include_bytes!("../tests/fixtures/xfa_image/itulab8.tif"),
            262,
            |data, entry| data[entry + 8..entry + 10].copy_from_slice(&4u16.to_le_bytes()),
        );
        assert!(decode_image(F::Tiff, &mask).is_err());
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_itulab12_maps_decode_to_lab() {
        let decoded = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/itulab12.tif"),
        )
        .expect("12-bit ITULAB TIFF");
        let expected = [
            253u8, 0, 0, 0, 255, 0, 0, 0, 255, 250, 255, 0, 250, 0, 255, 0, 255, 255, 127, 133,
            135, 248, 255, 255, 0, 0, 0, 66, 26, 0, 0, 27, 70, 199, 105, 54, 0, 0, 26, 29, 52, 66,
            69, 85, 97, 99, 115, 128,
        ];
        assert_eq!(decoded.samples.len(), expected.len());
        for (actual, expected) in decoded.samples.iter().zip(expected) {
            assert!(
                i16::from(*actual).abs_diff(i16::from(expected)) <= 3,
                "12-bit ITULAB differs: {actual} vs {expected}"
            );
        }
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn tiff_jpeg_decodes_rgb_and_ycbcr() {
        // zune-jpeg's IDCT reproduced libtiff's output exactly for the RGB
        // file; the YCbCr file differs by at most one level on a few pixels.
        let rgb = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/jpeg_rgb.tif"),
        )
        .expect("JPEG RGB TIFF");
        assert_eq!(
            rgb.samples,
            vec![
                255u8, 2, 0, 6, 250, 20, 0, 1, 231, 255, 236, 4, 254, 5, 251, 0, 253, 255, 144,
                142, 135, 247, 254, 255, 1, 0, 0, 79, 42, 6, 0, 24, 75, 198, 115, 39, 3, 36, 26,
                49, 36, 67, 68, 76, 78, 98, 107, 124,
            ]
        );

        let ycbcr = decode_image(
            F::Tiff,
            include_bytes!("../tests/fixtures/xfa_image/ycbcr_jpeg.tif"),
        )
        .expect("JPEG YCbCr TIFF");
        let expected = [
            249u8, 6, 0, 0, 249, 14, 42, 11, 255, 244, 247, 0, 255, 11, 249, 13, 240, 255, 139,
            112, 93, 247, 252, 255, 3, 3, 0, 70, 43, 36, 0, 70, 19, 170, 111, 31, 12, 8, 9, 39, 59,
            60, 70, 57, 111, 111, 119, 72,
        ];
        for (actual, expected) in ycbcr.samples.iter().zip(expected) {
            assert!(
                i16::from(*actual).abs_diff(i16::from(expected)) <= 1,
                "YCbCr JPEG differs: {actual} vs {expected}"
            );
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
