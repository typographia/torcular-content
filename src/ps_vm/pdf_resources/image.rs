use std::collections::BTreeMap;

use torcular_display::{Bpc, ImageRasterizer};
use torcular_syntax::lopdf::{Dictionary, Object};
use torcular_syntax::Document;

use super::{deref, resolve_color_space, resolve_inline_color_space, PdfColorSpace};
use crate::interp::{image_xobject_data, parse_default_color_spaces, DefaultColorSpaces};
use crate::ps_vm::{ImageAlphaKind, ImageAlphaMask, ImageFilter, ImageSpec};

/// One-bit stencil mask payload (the stream/dictionary form of `/Mask`).
#[derive(Clone, Debug)]
pub(crate) struct MaskStencilSpec {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub decode: Option<Vec<f32>>,
}

/// Hard mask attached to a base image (`/Mask`): either colour-key ranges
/// compared against raw samples, or a one-bit stencil.
#[derive(Clone, Debug)]
pub(crate) enum ImageMaskSpec {
    Ranges(Vec<i64>),
    Stencil(MaskStencilSpec),
}

/// Grayscale soft mask (`/SMask`) with optional `/Matte` correction array.
#[derive(Clone, Debug)]
pub(crate) struct SoftMaskSpec {
    pub width: u32,
    pub height: u32,
    pub bits: u8,
    pub space: PdfColorSpace,
    pub data: Vec<u8>,
    pub decode: Option<Vec<f32>>,
    pub matte: Option<Vec<f32>>,
}

/// `CCITTFaxDecode` parameters (ISO 32000-1 7.4.6, Table 11).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CcittParams {
    pub k: i16,
    pub columns: u16,
    pub black_is_1: bool,
}

/// Fully parsed image payload handed to the shared non-rasterizer decoder by
/// the PDF and PostScript image paths.
#[derive(Clone, Debug)]
pub(crate) struct ImageDecodeRequest {
    pub width: u32,
    pub height: u32,
    pub bits: u8,
    pub space: PdfColorSpace,
    pub data: Vec<u8>,
    pub decode: Option<Vec<f32>>,
    pub filter: ImageFilter,
    pub image_mask: bool,
    pub mask: Option<ImageMaskSpec>,
    pub smask: Option<SoftMaskSpec>,
    pub ccitt: Option<CcittParams>,
    pub jbig2_globals: Option<std::sync::Arc<[u8]>>,
    pub context: &'static str,
}

fn device_components(space: &PdfColorSpace) -> Option<u8> {
    match space {
        PdfColorSpace::Gray => Some(1),
        PdfColorSpace::Rgb => Some(3),
        PdfColorSpace::Cmyk => Some(4),
        _ => None,
    }
}

fn image_filter_from_names(names: &[&[u8]]) -> ImageFilter {
    if names.iter().any(|name| *name == b"DCTDecode") {
        ImageFilter::Dct
    } else if names.iter().any(|name| *name == b"JPXDecode") {
        ImageFilter::Jpx
    } else if names.iter().any(|name| *name == b"CCITTFaxDecode") {
        ImageFilter::Ccitt
    } else if names.iter().any(|name| *name == b"JBIG2Decode") {
        ImageFilter::Jbig2
    } else {
        ImageFilter::Raw
    }
}

fn image_space(
    document: &Document,
    object: &Object,
    color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
) -> Option<PdfColorSpace> {
    match deref(document, object) {
        Object::Name(name) => color_spaces
            .get(name.as_slice())
            .cloned()
            .or_else(|| PdfColorSpace::from_name(name.as_slice()))
            .or_else(|| resolve_color_space(document, object, 0)),
        _ => resolve_color_space(document, object, 0),
    }
}

fn image_object<'a>(
    document: Option<&'a Document>,
    dict: &'a Dictionary,
    keys: &[&[u8]],
) -> Option<&'a Object> {
    for key in keys {
        let object = match document {
            Some(document) => dict.get_deref(key, document).ok(),
            None => dict.get(key).ok(),
        };
        if let Some(object) = object {
            if !matches!(object, Object::Null) {
                return Some(object);
            }
        }
    }
    None
}

fn image_i64(document: Option<&Document>, dict: &Dictionary, keys: &[&[u8]]) -> Option<i64> {
    image_object(document, dict, keys).and_then(|object| object.as_i64().ok())
}

fn image_bool(document: Option<&Document>, dict: &Dictionary, keys: &[&[u8]]) -> bool {
    image_object(document, dict, keys)
        .and_then(|object| object.as_bool().ok())
        .unwrap_or(false)
}

fn image_dimensions(
    document: Option<&Document>,
    dict: &Dictionary,
    context: &str,
) -> Result<(u32, u32), String> {
    let width = image_i64(document, dict, &[b"Width", b"W"])
        .ok_or_else(|| format!("{context} has no Width"))?;
    let height = image_i64(document, dict, &[b"Height", b"H"])
        .ok_or_else(|| format!("{context} has no Height"))?;
    if width <= 0 || height <= 0 {
        return Err(format!("{context} has invalid dimensions {width}x{height}"));
    }
    let width = u32::try_from(width).map_err(|_| format!("{context} Width is too large"))?;
    let height = u32::try_from(height).map_err(|_| format!("{context} Height is too large"))?;
    Ok((width, height))
}

fn image_decode_array(
    document: Option<&Document>,
    dict: &Dictionary,
) -> Result<Option<Vec<f32>>, String> {
    image_number_array(document, dict, &[b"Decode", b"D"], "pdf image /Decode")
}

fn image_number_array(
    document: Option<&Document>,
    dict: &Dictionary,
    keys: &[&[u8]],
    label: &str,
) -> Result<Option<Vec<f32>>, String> {
    let Some(object) = image_object(document, dict, keys) else {
        return Ok(None);
    };
    let resolved = match document {
        Some(document) => deref(document, object),
        None => object,
    };
    let Object::Array(array) = resolved else {
        return Err(format!("{label} must be an array"));
    };
    let mut values = Vec::with_capacity(array.len());
    for item in array {
        let item = match document {
            Some(document) => deref(document, item),
            None => item,
        };
        match item {
            Object::Integer(value) => values.push(*value as f32),
            Object::Real(value) => values.push(*value),
            Object::Null => {}
            _ => return Err(format!("{label} entries must be numbers")),
        }
    }
    Ok(Some(values))
}

fn read_sample_msb(row: &[u8], bit: usize, bits: usize) -> u32 {
    match bits {
        8 => u32::from(row[bit / 8]),
        16 => u32::from(u16::from_be_bytes([row[bit / 8], row[bit / 8 + 1]])),
        _ => {
            let mut value = 0u32;
            for offset in 0..bits {
                let position = bit + offset;
                let byte = row[position / 8];
                value = (value << 1) | u32::from((byte >> (7 - position % 8)) & 1);
            }
            value
        }
    }
}

fn decoded_component_value(
    decode: Option<&[f32]>,
    component: usize,
    sample: u32,
    maximum: u32,
    default: (f32, f32),
) -> f32 {
    let (minimum, maximum_value) = decode
        .and_then(|decode| {
            (decode.len() >= component * 2 + 2)
                .then(|| (decode[component * 2], decode[component * 2 + 1]))
        })
        .unwrap_or(default);
    if maximum == 0 {
        return minimum;
    }
    let raw = sample as f32 / maximum as f32;
    minimum + raw * (maximum_value - minimum)
}

fn decoded_index_value(decode: Option<&[f32]>, sample: u32, maximum: u32) -> f32 {
    match decode.and_then(|decode| (decode.len() >= 2).then(|| (decode[0], decode[1]))) {
        Some((minimum, maximum_value)) => {
            let raw = if maximum == 0 {
                0.0
            } else {
                sample as f32 / maximum as f32
            };
            (minimum + raw * (maximum_value - minimum)).round()
        }
        None => sample as f32,
    }
}

fn convert_sampled_image(
    width: u32,
    height: u32,
    bits: u8,
    space: &PdfColorSpace,
    data: &[u8],
    decode: Option<&[f32]>,
    context: &str,
) -> Result<ImageSpec, String> {
    if !matches!(bits, 1 | 2 | 4 | 8 | 16) {
        return Err(format!(
            "{context} uses {bits} bits per component; supported values are 1, 2, 4, 8 and 16"
        ));
    }
    let source_components = space.components();
    if source_components == 0 {
        return Err(format!("{context} colour space has no components"));
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} dimensions overflow"))?;
    let row_bits = (width as usize)
        .checked_mul(source_components)
        .and_then(|value| value.checked_mul(bits as usize))
        .ok_or_else(|| format!("{context} row size overflow"))?;
    let row_bytes = row_bits.div_ceil(8);
    let needed = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} sample size overflow"))?;
    if data.len() < needed {
        return Err(format!(
            "{context} data is {} bytes, expected at least {needed}",
            data.len()
        ));
    }
    let maximum = (1u32 << bits) - 1;
    let bits_usize = bits as usize;
    let indexed = matches!(
        space,
        PdfColorSpace::Indexed { .. } | PdfColorSpace::IndexedPalette { .. }
    );
    if let Some(components) = device_components(space) {
        let count = components as usize;
        let mut out = Vec::with_capacity(pixels.saturating_mul(count));
        for y in 0..height as usize {
            let row = &data[y * row_bytes..(y + 1) * row_bytes];
            for x in 0..width as usize {
                for component in 0..count {
                    let sample =
                        read_sample_msb(row, (x * count + component) * bits_usize, bits_usize);
                    let value =
                        decoded_component_value(decode, component, sample, maximum, (0.0, 1.0))
                            .clamp(0.0, 1.0);
                    out.push((value * 255.0).round() as u8);
                }
            }
        }
        return Ok(ImageSpec {
            width,
            height,
            components,
            filter: ImageFilter::Raw,
            data: out,
            alpha: None,
        });
    }
    let mut out = Vec::with_capacity(pixels.saturating_mul(4));
    let mut output_components: Option<usize> = None;
    let mut values = Vec::with_capacity(source_components);
    let lab = matches!(space, PdfColorSpace::Lab);
    for y in 0..height as usize {
        let row = &data[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..width as usize {
            values.clear();
            if indexed {
                let sample = read_sample_msb(row, x * bits_usize, bits_usize);
                values.push(decoded_index_value(decode, sample, maximum));
            } else {
                for component in 0..source_components {
                    let sample = read_sample_msb(
                        row,
                        (x * source_components + component) * bits_usize,
                        bits_usize,
                    );
                    let default = if lab {
                        if component == 0 {
                            (0.0, 100.0)
                        } else {
                            (-128.0, 127.0)
                        }
                    } else {
                        (0.0, 1.0)
                    };
                    let value =
                        decoded_component_value(decode, component, sample, maximum, default);
                    values.push(if lab { value } else { value.clamp(0.0, 1.0) });
                }
            }
            let (base, components) = space
                .resolve(&values)
                .map_err(|error| colour_conversion_error(context, error))?;
            let Some(count) = device_components(&base) else {
                return Err(format!(
                    "{context} colour space does not reduce to a device space"
                ));
            };
            if let Some(existing) = output_components {
                if existing != count as usize {
                    return Err(format!(
                        "{context} colour conversion has inconsistent arity"
                    ));
                }
            } else {
                output_components = Some(count as usize);
            }
            for value in components.iter().take(count as usize) {
                out.push((value.clamp(0.0, 1.0) * 255.0).round() as u8);
            }
        }
    }
    Ok(ImageSpec {
        width,
        height,
        components: output_components.unwrap_or(1) as u8,
        filter: ImageFilter::Raw,
        data: out,
        alpha: None,
    })
}

fn convert_raw_mask(
    width: u32,
    height: u32,
    data: &[u8],
    decode: Option<&[f32]>,
    context: &str,
) -> Result<ImageSpec, String> {
    let row_bytes = (width as usize).div_ceil(8);
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} dimensions overflow"))?;
    let needed = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} mask size overflow"))?;
    if data.len() < needed {
        return Err(format!(
            "{context} data is {} bytes, expected at least {needed}",
            data.len()
        ));
    }
    let mut out = Vec::with_capacity(pixels);
    for y in 0..height as usize {
        let row = &data[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..width as usize {
            let sample = u32::from((row[x / 8] >> (7 - x % 8)) & 1);
            let fraction =
                decoded_component_value(decode, 0, sample, 1, (0.0, 1.0)).clamp(0.0, 1.0);
            out.push(((1.0 - fraction).clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    Ok(ImageSpec {
        width,
        height,
        components: 1,
        filter: ImageFilter::Mask,
        data: out,
        alpha: None,
    })
}

fn has_smask(document: &Document, dict: &Dictionary) -> bool {
    matches!(dict.get_deref(b"SMask", document), Ok(object) if !matches!(object, Object::Null))
}

fn smask_has_matte(document: &Document, dict: &Dictionary) -> bool {
    let Ok(Object::Stream(smask)) = dict.get_deref(b"SMask", document) else {
        return false;
    };
    matches!(smask.dict.get_deref(b"Matte", document), Ok(object) if !matches!(object, Object::Null))
}

fn image_spec_to_rgba(spec: &ImageSpec, context: &str) -> Result<Vec<u8>, String> {
    let pixels = (spec.width as usize)
        .checked_mul(spec.height as usize)
        .ok_or_else(|| format!("{context} dimensions overflow"))?;
    let mut out = Vec::with_capacity(pixels.saturating_mul(4));
    match spec.components {
        1 => {
            if spec.data.len() < pixels {
                return Err(format!(
                    "{context} base samples are shorter than its dimensions"
                ));
            }
            for &gray in &spec.data[..pixels] {
                out.extend_from_slice(&[gray, gray, gray, 255]);
            }
        }
        3 => {
            if spec.data.len() < pixels.saturating_mul(3) {
                return Err(format!(
                    "{context} base samples are shorter than its dimensions"
                ));
            }
            for rgb in spec.data[..pixels * 3].chunks_exact(3) {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        4 => {
            if spec.data.len() < pixels.saturating_mul(4) {
                return Err(format!(
                    "{context} base samples are shorter than its dimensions"
                ));
            }
            for cmyk in spec.data[..pixels * 4].chunks_exact(4) {
                let rgb = torcular_display::cmyk::to_rgb(cmyk[0], cmyk[1], cmyk[2], cmyk[3]);
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        other => {
            return Err(format!(
                "{context} colour conversion produced {other} components"
            ))
        }
    }
    Ok(out)
}

fn mask_range_hits(
    width: u32,
    height: u32,
    bits: u8,
    components: usize,
    data: &[u8],
    ranges: &[i64],
    context: &str,
) -> Result<Vec<bool>, String> {
    if !matches!(bits, 1 | 2 | 4 | 8 | 16) {
        return Err(format!(
            "{context} uses {bits} bits per component; supported values are 1, 2, 4, 8 and 16"
        ));
    }
    if components == 0 {
        return Err(format!("{context} colour space has no components"));
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} dimensions overflow"))?;
    let mut hits = vec![false; pixels];
    if ranges.len() < components * 2 {
        return Ok(hits);
    }
    let row_bits = (width as usize)
        .checked_mul(components)
        .and_then(|value| value.checked_mul(bits as usize))
        .ok_or_else(|| format!("{context} row size overflow"))?;
    let row_bytes = row_bits.div_ceil(8);
    let needed = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} sample size overflow"))?;
    if data.len() < needed {
        return Err(format!(
            "{context} data is {} bytes, expected at least {needed}",
            data.len()
        ));
    }
    let maximum = i64::from((1u32 << bits) - 1);
    let bits_usize = bits as usize;
    for y in 0..height as usize {
        let row = &data[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..width as usize {
            let mut masked = true;
            for component in 0..components {
                let sample =
                    read_sample_msb(row, (x * components + component) * bits_usize, bits_usize);
                let low = ranges[component * 2].clamp(0, maximum);
                let high = ranges[component * 2 + 1].clamp(0, maximum);
                let value = i64::from(sample);
                if value < low || value > high {
                    masked = false;
                    break;
                }
            }
            hits[y * width as usize + x] = masked;
        }
    }
    Ok(hits)
}

fn apply_hard_mask(
    base: &ImageSpec,
    width: u32,
    height: u32,
    hits: Option<&[bool]>,
    stencil: Option<&ImageSpec>,
    context: &str,
) -> Result<ImageSpec, String> {
    let mut rgba = image_spec_to_rgba(base, context)?;
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} dimensions overflow"))?;
    if let Some(hits) = hits {
        for (index, masked) in hits.iter().enumerate().take(pixels) {
            if *masked {
                rgba[index * 4 + 3] = 0;
            }
        }
    }
    if let Some(stencil) = stencil {
        let stencil_width = stencil.width as usize;
        let stencil_height = stencil.height as usize;
        let stencil_pixels = stencil_width
            .checked_mul(stencil_height)
            .ok_or_else(|| format!("{context} /Mask dimensions overflow"))?;
        if stencil_width == 0 || stencil_height == 0 || stencil.data.len() < stencil_pixels {
            return Err(format!("{context} /Mask stencil is invalid"));
        }
        for y in 0..height as usize {
            let sy = (y * stencil_height / height as usize).min(stencil_height - 1);
            for x in 0..width as usize {
                let sx = (x * stencil_width / width as usize).min(stencil_width - 1);
                let index = (y * width as usize + x) * 4;
                let alpha = u32::from(rgba[index + 3]);
                let coverage = u32::from(stencil.data[sy * stencil_width + sx]);
                rgba[index + 3] = ((alpha * coverage) / 255) as u8;
            }
        }
    }
    Ok(ImageSpec {
        width,
        height,
        components: 4,
        filter: ImageFilter::Raw,
        data: rgba,
        alpha: None,
    })
}

fn matte_device_rgb(base: &PdfColorSpace, components: &[f32]) -> Result<[f32; 3], String> {
    let value = |index: usize| -> f32 {
        components
            .get(index)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
            * 255.0
    };
    match base {
        PdfColorSpace::Gray => {
            let gray = value(0);
            Ok([gray, gray, gray])
        }
        PdfColorSpace::Rgb => Ok([value(0), value(1), value(2)]),
        PdfColorSpace::Cmyk => {
            let sample = |index: usize| value(index).round() as u8;
            let rgb = torcular_display::cmyk::to_rgb(sample(0), sample(1), sample(2), sample(3));
            Ok([f32::from(rgb[0]), f32::from(rgb[1]), f32::from(rgb[2])])
        }
        _ => Err("colour space does not reduce to a device space".to_string()),
    }
}

fn matte_rgb_from_space(space: &PdfColorSpace, matte: &[f32]) -> Result<Option<[f32; 3]>, String> {
    if matte.len() != space.components() {
        return Ok(None);
    }
    match space {
        PdfColorSpace::Gray | PdfColorSpace::Rgb | PdfColorSpace::Cmyk => {
            Ok(Some(matte_device_rgb(space, matte)?))
        }
        _ => {
            let (base, components) = space.resolve(matte)?;
            if device_components(&base).is_none() {
                return Err("colour space does not reduce to a device space".to_string());
            }
            Ok(Some(matte_device_rgb(&base, &components)?))
        }
    }
}

fn apply_matte_pixel(rgb: [u8; 3], alpha: u8, matte: [f32; 3]) -> [u8; 3] {
    if alpha == 0 {
        return [255, 255, 255];
    }
    let alpha = f32::from(alpha);
    let channel = |value: u8, matte: f32| -> u8 {
        let corrected = (f32::from(value) - matte) * 255.0 / alpha + matte;
        corrected.round().clamp(0.0, 255.0) as u8
    };
    [
        channel(rgb[0], matte[0]),
        channel(rgb[1], matte[1]),
        channel(rgb[2], matte[2]),
    ]
}

fn decode_dct_raw_samples(
    data: &[u8],
    width: u32,
    height: u32,
    space: &PdfColorSpace,
    context: &str,
) -> Result<Vec<u8>, String> {
    let mut decoder = jpeg_decoder::Decoder::new(data);
    decoder.set_color_transform(jpeg_decoder::ColorTransform::RGB);
    let pixels = decoder
        .decode()
        .map_err(|error| format!("{context} DCT decode: {error}"))?;
    let info = decoder
        .info()
        .ok_or_else(|| format!("{context} DCT decode has no image info"))?;
    if u32::from(info.width) != width || u32::from(info.height) != height {
        return Err(format!(
            "{context} DCT dimensions {}x{} do not match {}x{}",
            info.width, info.height, width, height
        ));
    }
    let precision = dct_precision(data).unwrap_or(8);
    let (pixels, components) = if precision > 8 {
        let channels = match info.pixel_format {
            jpeg_decoder::PixelFormat::L16 => 1usize,
            jpeg_decoder::PixelFormat::RGB24 => 3usize,
            jpeg_decoder::PixelFormat::CMYK32 => 4usize,
            other => {
                return Err(format!(
                    "{context} high-bit-depth DCT pixel format {other:?} is not supported"
                ))
            }
        };
        if !pixels.len().is_multiple_of(2) {
            return Err(format!("{context} 16-bit DCT sample buffer is truncated"));
        }
        let shift = precision.saturating_sub(8) as u32;
        let mut samples = Vec::with_capacity(pixels.len() / 2);
        for sample in pixels.chunks_exact(2) {
            let value = u32::from(u16::from_ne_bytes([sample[0], sample[1]]));
            samples.push((value >> shift).min(255) as u8);
        }
        if channels == 4 && jpeg_has_adobe_marker(data) {
            for byte in &mut samples {
                *byte = 255 - *byte;
            }
        }
        (samples, channels)
    } else {
        match info.pixel_format {
            jpeg_decoder::PixelFormat::L8 => (pixels, 1usize),
            jpeg_decoder::PixelFormat::RGB24 => (pixels, 3usize),
            jpeg_decoder::PixelFormat::CMYK32 => {
                let mut pixels = pixels;
                if jpeg_has_adobe_marker(data) {
                    for byte in &mut pixels {
                        *byte = 255 - *byte;
                    }
                }
                (pixels, 4usize)
            }
            jpeg_decoder::PixelFormat::L16 => {
                return Err(format!("{context} 16-bit DCT samples are not supported"))
            }
        }
    };
    if components != space.components() {
        return Err(format!(
            "{context} DCT has {components} components but its colour space needs {}",
            space.components()
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(components))
        .ok_or_else(|| format!("{context} DCT dimensions overflow"))?;
    if pixels.len() < expected {
        return Err(format!(
            "{context} DCT decoded {} bytes, expected {expected}",
            pixels.len()
        ));
    }
    Ok(pixels)
}

fn dct_precision(data: &[u8]) -> Option<u8> {
    let mut index = 2usize;
    while index + 4 <= data.len() {
        if data[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = data[index + 1];
        index += 2;
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if marker == 0xDA || index + 2 > data.len() {
            break;
        }
        let length = usize::from(u16::from_be_bytes([data[index], data[index + 1]]));
        if length < 2 || index + length > data.len() {
            break;
        }
        if matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        ) {
            return data.get(index + 2).copied();
        }
        index += length;
    }
    None
}

fn decode_jpx_raw_samples(
    data: &[u8],
    width: u32,
    height: u32,
    space: &PdfColorSpace,
    context: &str,
) -> Result<(Vec<u8>, Option<(u32, u32, Vec<u8>)>), String> {
    let settings = hayro_jpeg2000::DecodeSettings::default();
    let jpx = hayro_jpeg2000::Image::new(data, &settings)
        .map_err(|error| format!("{context} JPX decode: {error}"))?;
    if jpx.width() != width || jpx.height() != height {
        return Err(format!(
            "{context} JPX dimensions {}x{} do not match {}x{}",
            jpx.width(),
            jpx.height(),
            width,
            height
        ));
    }
    let components = jpx.color_space().num_channels() as usize;
    if components != space.components() {
        return Err(format!(
            "{context} JPX has {components} components but its colour space needs {}",
            space.components()
        ));
    }
    let has_alpha = jpx.has_alpha();
    let channels = components + usize::from(has_alpha);
    let mut decoder = hayro_jpeg2000::DecoderContext::default();
    let decoded = jpx
        .decode(&mut decoder)
        .map_err(|error| format!("{context} JPX decode: {error}"))?;
    let pixels = decoded.data_u8();
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(channels))
        .ok_or_else(|| format!("{context} JPX dimensions overflow"))?;
    if pixels.len() < expected {
        return Err(format!(
            "{context} JPX decoded {} bytes, expected {expected}",
            pixels.len()
        ));
    }
    if !has_alpha {
        return Ok((pixels[..expected].to_vec(), None));
    }
    let pixel_count = width as usize * height as usize;
    let mut samples = Vec::with_capacity(pixel_count * components);
    let mut alpha = Vec::with_capacity(pixel_count);
    for pixel in pixels[..expected].chunks_exact(channels) {
        samples.extend_from_slice(&pixel[..components]);
        alpha.push(pixel[components]);
    }
    Ok((samples, Some((width, height, alpha))))
}

fn decode_ccitt_raw_samples(
    data: &[u8],
    width: u32,
    height: u32,
    params: CcittParams,
    context: &str,
) -> Result<Vec<u8>, String> {
    if params.k > 0 {
        return Err(format!("{context} CCITT Group 3 2D is not supported"));
    }
    let decoded_width = if params.columns != 0 {
        u32::from(params.columns)
    } else {
        width
    };
    if decoded_width != width {
        return Err(format!(
            "{context} CCITT /Columns {decoded_width} does not match width {width}"
        ));
    }
    if width == 0 || height == 0 || width > 65535 || height > 65535 {
        return Err(format!("{context} CCITT dimensions are invalid"));
    }
    let row_bytes = (width as usize).div_ceil(8);
    let total = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} CCITT dimensions overflow"))?;
    let mut out = vec![0xffu8; total];
    let mut row_index = 0usize;
    let mut line = |transitions: &[u16]| {
        if row_index >= height as usize {
            return;
        }
        paint_ccitt_raw_row(
            &mut out[row_index * row_bytes..(row_index + 1) * row_bytes],
            width as usize,
            transitions,
        );
        row_index += 1;
    };
    if params.k == 0 {
        decode_ccitt_g3_raw_samples(
            data,
            width as usize,
            height as usize,
            row_bytes,
            &mut out,
        )
        .ok_or_else(|| format!("{context} CCITT Group 3 decode failed"))?;
    } else {
        fax::decoder::decode_g4(
            data.iter().copied(),
            width as u16,
            Some(height as u16),
            &mut line,
        )
        .ok_or_else(|| format!("{context} CCITT decode failed"))?;
    }
    if params.black_is_1 {
        for byte in &mut out {
            *byte = !*byte;
        }
    }
    Ok(out)
}

fn paint_ccitt_raw_row(row: &mut [u8], width: usize, transitions: &[u16]) {
    let mut black = false;
    let mut start = 0usize;
    for &position in transitions {
        let position = usize::from(position).min(width);
        if black {
            for bit in start..position {
                row[bit / 8] &= !(1 << (7 - bit % 8));
            }
        }
        black = !black;
        start = position;
    }
    if black {
        for bit in start..width {
            row[bit / 8] &= !(1 << (7 - bit % 8));
        }
    }
}

/// Decodes one-dimensional Group 3 rows (T.4 1D, `/K 0`) into packed PDF
/// samples.  EOL-framed rows and bare width-delimited rows are both handled;
/// trailing padding bytes keep the run-code lookahead satisfied at stream end.
fn decode_ccitt_g3_raw_samples(
    data: &[u8],
    width: usize,
    height: usize,
    row_bytes: usize,
    out: &mut [u8],
) -> Option<()> {
    use fax::BitReader as _;
    if data.is_empty() {
        return None;
    }
    let input = data
        .iter()
        .copied()
        .chain(std::iter::repeat(0u8).take(2))
        .map(Ok::<u8, std::convert::Infallible>);
    let mut reader = fax::ByteReader::new(input).ok()?;
    let eol_framed = reader.peek(12) == Some(1);
    if eol_framed {
        reader.consume(12).ok()?;
    }
    let mut transitions: Vec<u16> = Vec::new();
    for row_index in 0..height {
        if reader.peek(1).is_none() {
            return Some(());
        }
        transitions.clear();
        let mut x = 0usize;
        let mut black = false;
        let mut codes = 0usize;
        while x < width {
            let mut run = 0u32;
            loop {
                let part = if black {
                    fax::maps::black::decode(&mut reader)?
                } else {
                    fax::maps::white::decode(&mut reader)?
                };
                run = run.saturating_add(u32::from(part));
                if part < 64 {
                    break;
                }
            }
            x = x.saturating_add(run as usize);
            transitions.push(x.min(width) as u16);
            black = !black;
            codes += 1;
            if codes > width + 16 {
                return None;
            }
        }
        paint_ccitt_raw_row(
            &mut out[row_index * row_bytes..(row_index + 1) * row_bytes],
            width,
            &transitions,
        );
        if row_index + 1 < height && eol_framed {
            let mut fill = 0usize;
            while reader.peek(12) != Some(1) {
                if reader.peek(1) == Some(0) && fill < 16 {
                    reader.consume(1).ok()?;
                    fill += 1;
                } else {
                    return None;
                }
            }
            reader.consume(12).ok()?;
        }
    }
    Some(())
}

fn decode_jbig2_raw_samples(
    data: &[u8],
    width: u32,
    height: u32,
    globals_data: Option<&[u8]>,
    context: &str,
) -> Result<Vec<u8>, String> {
    struct BitsDecoder {
        data: Vec<u8>,
        width: usize,
        row_bytes: usize,
        row: usize,
        column: usize,
    }

    impl BitsDecoder {
        fn push(&mut self, black: bool) {
            if self.row < self.data.len() / self.row_bytes.max(1) && self.column < self.width {
                if !black {
                    let index = self.row * self.row_bytes + self.column / 8;
                    if let Some(slot) = self.data.get_mut(index) {
                        *slot |= 1 << (7 - self.column % 8);
                    }
                }
            }
            self.column += 1;
            if self.column >= self.width {
                self.column = 0;
                self.row += 1;
            }
        }
    }

    impl hayro_jbig2::Decoder for BitsDecoder {
        fn push_pixel(&mut self, black: bool) {
            self.push(black);
        }

        fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
            for _ in 0..chunk_count.saturating_mul(8) {
                self.push(black);
            }
        }

        fn next_line(&mut self) {}
    }

    let settings = hayro_jbig2::DecodeSettings::default();
    let globals = match globals_data {
        Some(data) => Some(
            hayro_jbig2::Globals::new(data, &settings)
                .map_err(|error| format!("{context} JBIG2 globals: {error}"))?,
        ),
        None => None,
    };
    let page = hayro_jbig2::Page::new_embedded_with_size(
        data,
        globals.as_ref(),
        &settings,
        Some(width),
        Some(height),
    )
    .map_err(|error| format!("{context} JBIG2 decode: {error}"))?;
    if page.width() != width || page.height() != height {
        return Err(format!(
            "{context} JBIG2 dimensions {}x{} do not match {width}x{height}",
            page.width(),
            page.height()
        ));
    }
    let row_bytes = (width as usize).div_ceil(8);
    let total = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} JBIG2 dimensions overflow"))?;
    let mut decoder = BitsDecoder {
        data: vec![0u8; total],
        width: width as usize,
        row_bytes,
        row: 0,
        column: 0,
    };
    page.decode(&mut decoder)
        .map_err(|error| format!("{context} JBIG2 decode: {error}"))?;
    Ok(decoder.data)
}

fn jpeg_has_adobe_marker(data: &[u8]) -> bool {
    let mut offset = 2usize;
    while offset + 4 <= data.len() {
        if data[offset] != 0xFF {
            return false;
        }
        let marker = data[offset + 1];
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            offset += 2;
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return false;
        }
        let length = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        if length < 2 || offset + 2 + length > data.len() {
            return false;
        }
        if marker == 0xEE {
            let segment = &data[offset + 4..offset + 2 + length];
            if segment.starts_with(b"Adobe") {
                return true;
            }
        }
        offset += 2 + length;
    }
    false
}

fn soft_mask_alpha_data(
    smask: &SoftMaskSpec,
    context: &str,
) -> Result<(u32, u32, Vec<u8>), String> {
    let smask_context = format!("{context} /SMask");
    let alpha = if smask.bits == 8 && smask.decode.is_none() {
        convert_raw_samples(
            i64::from(smask.width),
            i64::from(smask.height),
            &smask.space,
            smask.data.clone(),
            &smask_context,
        )?
    } else {
        convert_sampled_image(
            smask.width,
            smask.height,
            smask.bits,
            &smask.space,
            &smask.data,
            smask.decode.as_deref(),
            &smask_context,
        )?
    };
    if alpha.components != 1 {
        return Err(format!(
            "{context} /SMask colour space does not produce grayscale alpha"
        ));
    }
    Ok((smask.width, smask.height, alpha.data))
}

fn codec_alpha_mask(
    base_space: &PdfColorSpace,
    bits: u8,
    smask: Option<SoftMaskSpec>,
    mask: Option<ImageMaskSpec>,
    context: &str,
) -> Result<Option<ImageAlphaMask>, String> {
    if let Some(smask) = smask {
        let (width, height, data) = soft_mask_alpha_data(&smask, context)?;
        let matte = match smask.matte.as_deref() {
            Some(values) => matte_rgb_from_space(base_space, values)
                .map_err(|error| format!("{context} /SMask /Matte: {error}"))?,
            None => None,
        };
        return Ok(Some(ImageAlphaMask {
            kind: ImageAlphaKind::Coverage {
                width,
                height,
                data,
            },
            matte,
        }));
    }
    if let Some(mask) = mask {
        match mask {
            ImageMaskSpec::Ranges(ranges) => {
                let components = u8::try_from(base_space.components())
                    .map_err(|_| format!("{context} colour space has too many components"))?;
                return Ok(Some(ImageAlphaMask {
                    kind: ImageAlphaKind::Ranges {
                        bits,
                        components,
                        ranges,
                    },
                    matte: None,
                }));
            }
            ImageMaskSpec::Stencil(spec) => {
                let mask_context = format!("{context} /Mask");
                let coverage = convert_raw_mask(
                    spec.width,
                    spec.height,
                    &spec.data,
                    spec.decode.as_deref(),
                    &mask_context,
                )?;
                return Ok(Some(ImageAlphaMask {
                    kind: ImageAlphaKind::Coverage {
                        width: spec.width,
                        height: spec.height,
                        data: coverage.data,
                    },
                    matte: None,
                }));
            }
        }
    }
    Ok(None)
}

fn apply_soft_mask(
    base: ImageSpec,
    base_space: &PdfColorSpace,
    smask: SoftMaskSpec,
    context: &str,
) -> Result<ImageSpec, String> {
    let (smask_width, smask_height, alpha_data) = soft_mask_alpha_data(&smask, context)?;
    let matte = match smask.matte.as_deref() {
        Some(values) => matte_rgb_from_space(base_space, values)
            .map_err(|error| format!("{context} /SMask /Matte: {error}"))?,
        None => None,
    };
    let smask_width = smask_width as usize;
    let smask_height = smask_height as usize;
    let pixels = (base.width as usize)
        .checked_mul(base.height as usize)
        .ok_or_else(|| format!("{context} /SMask dimensions overflow"))?;
    let base_rgba = image_spec_to_rgba(&base, context)?;
    let mut out = Vec::with_capacity(pixels.saturating_mul(4));
    for y in 0..base.height as usize {
        let sy = (y * smask_height / base.height as usize).min(smask_height - 1);
        for x in 0..base.width as usize {
            let sx = (x * smask_width / base.width as usize).min(smask_width - 1);
            let alpha = alpha_data
                .get(sy * smask_width + sx)
                .copied()
                .unwrap_or(255);
            let index = (y * base.width as usize + x) * 4;
            let mut rgb = [base_rgba[index], base_rgba[index + 1], base_rgba[index + 2]];
            if let Some(matte) = matte {
                rgb = apply_matte_pixel(rgb, alpha, matte);
            }
            out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
        }
    }
    Ok(ImageSpec {
        width: base.width,
        height: base.height,
        components: 4,
        filter: ImageFilter::Raw,
        data: out,
        alpha: None,
    })
}

fn convert_raster_base(
    width: u32,
    height: u32,
    bits: u8,
    space: &PdfColorSpace,
    data: Vec<u8>,
    decode: Option<&[f32]>,
    context: &str,
) -> Result<ImageSpec, String> {
    if bits == 8 && decode.is_none() {
        convert_raw_samples(i64::from(width), i64::from(height), space, data, context)
    } else {
        convert_sampled_image(width, height, bits, space, &data, decode, context)
    }
}

pub(crate) fn decode_image_request(request: ImageDecodeRequest) -> Result<ImageSpec, String> {
    let ImageDecodeRequest {
        width,
        height,
        bits,
        space,
        data,
        decode,
        filter,
        image_mask,
        mask,
        smask,
        ccitt,
        jbig2_globals,
        context,
    } = request;
    if image_mask {
        if filter != ImageFilter::Raw {
            return Err(format!(
                "{context} with {filter:?} codec is not lowered without a rasterizer"
            ));
        }
        if smask.is_some() {
            return Err(format!("{context} /SMask is not lowered"));
        }
        if mask.is_some() {
            return Err(format!("{context} /Mask is not lowered"));
        }
        return convert_raw_mask(width, height, &data, decode.as_deref(), context);
    }
    if filter != ImageFilter::Raw {
        if device_components(&space).is_none() {
            if matches!(filter, ImageFilter::Ccitt | ImageFilter::Jbig2) {
                let bits_data = match filter {
                    ImageFilter::Ccitt => decode_ccitt_raw_samples(
                        &data,
                        width,
                        height,
                        ccitt.unwrap_or_default(),
                        context,
                    )?,
                    ImageFilter::Jbig2 => decode_jbig2_raw_samples(
                        &data,
                        width,
                        height,
                        jbig2_globals.as_deref(),
                        context,
                    )?,
                    _ => unreachable!(),
                };
                return decode_image_request(ImageDecodeRequest {
                    width,
                    height,
                    bits: 1,
                    space,
                    data: bits_data,
                    decode,
                    filter: ImageFilter::Raw,
                    image_mask: false,
                    mask,
                    smask,
                    ccitt: None,
                    jbig2_globals: None,
                    context,
                });
            }
            let mut embedded_alpha = None;
            let samples = match filter {
                ImageFilter::Dct => decode_dct_raw_samples(&data, width, height, &space, context)?,
                ImageFilter::Jpx => {
                    let (samples, alpha) =
                        decode_jpx_raw_samples(&data, width, height, &space, context)?;
                    embedded_alpha = alpha;
                    samples
                }
                _ => {
                    return Err(format!(
                        "{context} with {filter:?} codec needs a device colour space"
                    ))
                }
            };
            let smask = if smask.is_none() && mask.is_none() {
                embedded_alpha.map(|(width, height, data)| SoftMaskSpec {
                    width,
                    height,
                    bits: 8,
                    space: PdfColorSpace::Gray,
                    data,
                    decode: None,
                    matte: None,
                })
            } else {
                smask
            };
            return decode_image_request(ImageDecodeRequest {
                width,
                height,
                bits: 8,
                space,
                data: samples,
                decode,
                filter: ImageFilter::Raw,
                image_mask: false,
                mask,
                smask,
                ccitt: None,
                jbig2_globals: None,
                context,
            });
        }
        let components = device_components(&space).ok_or_else(|| {
            format!("{context} with {filter:?} codec needs a device colour space")
        })?;
        let alpha = codec_alpha_mask(&space, bits, smask, mask, context)?;
        return Ok(ImageSpec {
            width,
            height,
            components,
            filter,
            data,
            alpha,
        });
    }
    let effective_mask = if smask.is_some() { None } else { mask };
    let mask_hits = match &effective_mask {
        Some(ImageMaskSpec::Ranges(ranges)) => Some(mask_range_hits(
            width,
            height,
            bits,
            space.components(),
            &data,
            ranges,
            context,
        )?),
        _ => None,
    };
    let stencil = match effective_mask {
        Some(ImageMaskSpec::Stencil(spec)) => Some(convert_raw_mask(
            spec.width,
            spec.height,
            &spec.data,
            spec.decode.as_deref(),
            &format!("{context} /Mask"),
        )?),
        _ => None,
    };
    let base = convert_raster_base(
        width,
        height,
        bits,
        &space,
        data,
        decode.as_deref(),
        context,
    )?;
    if let Some(smask) = smask {
        apply_soft_mask(base, &space, smask, context)
    } else if mask_hits.is_some() || stencil.is_some() {
        apply_hard_mask(
            &base,
            width,
            height,
            mask_hits.as_deref(),
            stencil.as_ref(),
            context,
        )
    } else {
        Ok(base)
    }
}

fn convert_raw_samples(
    width: i64,
    height: i64,
    space: &PdfColorSpace,
    data: Vec<u8>,
    context: &str,
) -> Result<ImageSpec, String> {
    let source_components = space.components();
    let expected = width
        .saturating_mul(height)
        .saturating_mul(source_components as i64);
    if width <= 0 || height <= 0 || expected <= 0 || data.len() < expected as usize {
        return Err(format!(
            "{context} data is {} bytes, expected {expected}",
            data.len()
        ));
    }
    if let Some(components) = device_components(space) {
        return Ok(ImageSpec {
            width: width as u32,
            height: height as u32,
            components,
            filter: ImageFilter::Raw,
            data,
            alpha: None,
        });
    }
    let pixels = (width as usize).saturating_mul(height as usize);
    let mut converted = Vec::with_capacity(pixels.saturating_mul(4));
    let mut output_components: Option<usize> = None;
    let indexed = matches!(
        space,
        PdfColorSpace::Indexed { .. } | PdfColorSpace::IndexedPalette { .. }
    );
    for pixel in 0..pixels {
        let offset = pixel * source_components;
        let raw = &data[offset..offset + source_components];
        let values: Vec<f32> = if indexed {
            vec![f32::from(raw[0])]
        } else if matches!(space, PdfColorSpace::Lab) {
            vec![
                f32::from(raw[0]) / 255.0 * 100.0,
                f32::from(raw[1]) - 128.0,
                f32::from(raw[2]) - 128.0,
            ]
        } else {
            raw.iter().map(|byte| f32::from(*byte) / 255.0).collect()
        };
        let (base, components) = space
            .resolve(&values)
            .map_err(|error| colour_conversion_error(context, error))?;
        let Some(count) = device_components(&base) else {
            return Err(format!(
                "{context} colour space does not reduce to a device space"
            ));
        };
        if let Some(existing) = output_components {
            if existing != count as usize {
                return Err(format!(
                    "{context} colour conversion has inconsistent arity"
                ));
            }
        } else {
            output_components = Some(count as usize);
        }
        for value in components.iter().take(count as usize) {
            converted.push((value.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    Ok(ImageSpec {
        width: width as u32,
        height: height as u32,
        components: output_components.unwrap_or(1) as u8,
        filter: ImageFilter::Raw,
        data: converted,
        alpha: None,
    })
}

#[cold]
fn colour_conversion_error(context: &str, error: String) -> String {
    format!("{context} colour conversion: {error}")
}

fn image_resolve<'a>(document: Option<&'a Document>, object: &'a Object) -> &'a Object {
    match document {
        Some(document) => deref(document, object),
        None => object,
    }
}

fn parse_pdf_smask(
    document: &Document,
    dict: &Dictionary,
    color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
) -> Result<Option<SoftMaskSpec>, String> {
    let Ok(object) = dict.get(b"SMask") else {
        return Ok(None);
    };
    let object = deref(document, object);
    let smask = match object {
        Object::Null => return Ok(None),
        Object::Stream(smask) => smask,
        _ => return Err("pdf image /SMask is not a stream".to_string()),
    };
    let sdict = &smask.dict;
    if image_bool(Some(document), sdict, &[b"ImageMask", b"IM"]) {
        return Err("pdf /SMask image mask stencil is not lowered".to_string());
    }
    let filter = image_filter_from_names(&smask.filters().unwrap_or_default());
    if filter != ImageFilter::Raw {
        return Err(format!(
            "pdf image /SMask with {filter:?} codec is not lowered without a rasterizer"
        ));
    }
    let (width, height) = image_dimensions(Some(document), sdict, "pdf image /SMask")?;
    let bits = image_i64(Some(document), sdict, &[b"BitsPerComponent", b"BPC"]).unwrap_or(8);
    let bits =
        u8::try_from(bits).map_err(|_| "pdf image /SMask bit depth is invalid".to_string())?;
    let space = match image_object(Some(document), sdict, &[b"ColorSpace", b"CS"]) {
        Some(object) => image_space(document, object, color_spaces)
            .ok_or_else(|| "pdf image /SMask colour space is not resolved".to_string())?,
        None => PdfColorSpace::Gray,
    };
    let decode = image_decode_array(Some(document), sdict)?;
    let matte = image_number_array(
        Some(document),
        sdict,
        &[b"Matte"],
        "pdf image /SMask /Matte",
    )?;
    let data = smask
        .decompressed_content()
        .map_err(|error| format!("pdf image /SMask decode: {error}"))?;
    Ok(Some(SoftMaskSpec {
        width,
        height,
        bits,
        space,
        data,
        decode,
        matte,
    }))
}

fn parse_mask_object(
    document: Option<&Document>,
    object: &Object,
    context: &str,
) -> Result<Option<ImageMaskSpec>, String> {
    let resolved = image_resolve(document, object);
    match resolved {
        Object::Null => Ok(None),
        Object::Array(array) => {
            let mut ranges = Vec::with_capacity(array.len());
            for item in array {
                match image_resolve(document, item) {
                    Object::Integer(value) => ranges.push(*value),
                    Object::Real(value) => ranges.push(*value as i64),
                    Object::Null => {}
                    _ => return Err(format!("{context} /Mask array entries must be numbers")),
                }
            }
            Ok(Some(ImageMaskSpec::Ranges(ranges)))
        }
        Object::Stream(stream) => {
            let dict = &stream.dict;
            if let Some(flag) = image_object(document, dict, &[b"ImageMask", b"IM"]) {
                match image_resolve(document, flag) {
                    Object::Boolean(true) | Object::Null => {}
                    Object::Boolean(false) => {
                        return Err(format!("{context} /Mask stencil must be an image mask"))
                    }
                    _ => return Err(format!("{context} /Mask ImageMask entry must be boolean")),
                }
            }
            let filter = image_filter_from_names(&stream.filters().unwrap_or_default());
            if filter != ImageFilter::Raw {
                return Err(format!(
                    "{context} /Mask with {filter:?} codec is not lowered without a rasterizer"
                ));
            }
            if let Some(bits) = image_i64(document, dict, &[b"BitsPerComponent", b"BPC"]) {
                if bits != 1 {
                    return Err(format!(
                        "{context} /Mask stencil uses {bits} bits per component; only 1-bit stencils are supported"
                    ));
                }
            }
            let (width, height) = image_dimensions(document, dict, &format!("{context} /Mask"))?;
            let decode = image_number_array(
                document,
                dict,
                &[b"Decode", b"D"],
                &format!("{context} /Mask /Decode"),
            )?;
            let data = stream
                .decompressed_content()
                .map_err(|error| format!("{context} /Mask decode: {error}"))?;
            Ok(Some(ImageMaskSpec::Stencil(MaskStencilSpec {
                width,
                height,
                data,
                decode,
            })))
        }
        _ => Err(format!(
            "{context} /Mask must be an array or stencil stream"
        )),
    }
}

fn image_spec_result(
    document: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
) -> Result<ImageSpec, String> {
    let dict = &stream.dict;
    let (width, height) = image_dimensions(Some(document), dict, "pdf image XObject")?;
    let image_mask = image_bool(Some(document), dict, &[b"ImageMask", b"IM"]);
    let filter = image_filter_from_names(&stream.filters().unwrap_or_default());
    if image_mask {
        if has_smask(document, dict) {
            return Err("pdf image mask /SMask is not lowered".to_string());
        }
        if image_object(Some(document), dict, &[b"Mask"]).is_some() {
            return Err("pdf image mask /Mask is not lowered".to_string());
        }
        let decode = image_decode_array(Some(document), dict)?;
        let data = stream
            .decompressed_content()
            .map_err(|error| format!("pdf image mask decode: {error}"))?;
        return decode_image_request(ImageDecodeRequest {
            width,
            height,
            bits: 1,
            space: PdfColorSpace::Gray,
            data,
            decode,
            filter,
            image_mask: true,
            mask: None,
            smask: None,
            ccitt: None,
            jbig2_globals: None,
            context: "pdf image mask",
        });
    }
    let color_space = image_object(Some(document), dict, &[b"ColorSpace", b"CS"])
        .ok_or_else(|| "pdf image has no ColorSpace".to_string())?;
    let space = image_space(document, color_space, color_spaces)
        .ok_or_else(|| "pdf image colour space is not resolved".to_string())?;
    if filter != ImageFilter::Raw {
        let bits = image_i64(Some(document), dict, &[b"BitsPerComponent", b"BPC"]).unwrap_or(8);
        let bits = u8::try_from(bits).map_err(|_| "pdf image bit depth is invalid".to_string())?;
        let smask = parse_pdf_smask(document, dict, color_spaces)?;
        let mask = if smask.is_some() {
            None
        } else if let Some(object) = image_object(Some(document), dict, &[b"Mask"]) {
            parse_mask_object(Some(document), object, "pdf image")?
        } else {
            None
        };
        if device_components(&space).is_some() {
            let components = device_components(&space).expect("checked device space");
            let alpha = codec_alpha_mask(&space, bits, smask, mask, "pdf image")?;
            let data = stream
                .decompressed_before_image_filter()
                .map_err(|error| format!("pdf image codec decode: {error}"))?;
            return Ok(ImageSpec {
                width,
                height,
                components,
                filter,
                data,
                alpha,
            });
        }
        let ccitt = (filter == ImageFilter::Ccitt).then(|| {
            let (k, columns, black_is_1) = crate::interp::ccitt_params(document, stream);
            CcittParams {
                k,
                columns,
                black_is_1,
            }
        });
        let jbig2_globals = if filter == ImageFilter::Jbig2 {
            crate::interp::jbig2_globals(document, stream)
                .map(|globals| std::sync::Arc::from(globals.as_slice()))
        } else {
            None
        };
        let decode = image_decode_array(Some(document), dict)?;
        let data = stream
            .decompressed_before_image_filter()
            .map_err(|error| format!("pdf image codec decode: {error}"))?;
        return decode_image_request(ImageDecodeRequest {
            width,
            height,
            bits,
            space,
            data,
            decode,
            filter,
            image_mask: false,
            mask,
            smask,
            ccitt,
            jbig2_globals,
            context: "pdf image",
        });
    }
    let bits = image_i64(Some(document), dict, &[b"BitsPerComponent", b"BPC"]).unwrap_or(8);
    let bits = u8::try_from(bits).map_err(|_| "pdf image bit depth is invalid".to_string())?;
    let decode = image_decode_array(Some(document), dict)?;
    let smask = parse_pdf_smask(document, dict, color_spaces)?;
    let mask = if smask.is_some() {
        None
    } else if let Some(object) = image_object(Some(document), dict, &[b"Mask"]) {
        parse_mask_object(Some(document), object, "pdf image")?
    } else {
        None
    };
    let data = stream
        .decompressed_content()
        .map_err(|error| format!("pdf image decode: {error}"))?;
    decode_image_request(ImageDecodeRequest {
        width,
        height,
        bits,
        space,
        data,
        decode,
        filter,
        image_mask: false,
        mask,
        smask,
        ccitt: None,
        jbig2_globals: None,
        context: "pdf image",
    })
}

pub(super) fn image_spec(
    document: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
) -> Option<ImageSpec> {
    image_spec_result(document, stream, color_spaces).ok()
}

/// Decodes one inline image's stream (created by the reader from a `BI`/`ID`/
/// `EI` sequence) into an [`ImageSpec`].  Device colour spaces keep their raw
/// samples; non-device spaces (Indexed/Lab/Separation/DeviceN) are converted
/// to device components per pixel for raw/Flate payloads, including 1/2/4/8/
/// 16-bit samples and `/Decode`.  Device-space DCT/JPX/CCITT/JBIG2 payloads
/// are passed through untouched, while non-device payloads decode content-side
/// (`jpeg-decoder`/`hayro-jpeg2000`/`fax`/`hayro-jbig2`) into raw samples.
/// `/ImageMask true` produces an [`ImageFilter::Mask`] stencil with 8-bit
/// coverage.
fn inline_ccitt_params(dict: &Dictionary) -> CcittParams {
    let parms = [b"DecodeParms".as_slice(), b"DP".as_slice()]
        .into_iter()
        .find_map(|key| dict.get(key).ok().and_then(|object| object.as_dict().ok()));
    let source = parms.unwrap_or(dict);
    let number = |key: &[u8]| source.get(key).ok().and_then(|object| object.as_i64().ok());
    CcittParams {
        k: number(b"K").unwrap_or(0).clamp(-32768, 32767) as i16,
        columns: number(b"Columns").unwrap_or(0).clamp(0, 65535) as u16,
        black_is_1: source
            .get(b"BlackIs1")
            .ok()
            .and_then(|object| object.as_bool().ok())
            .unwrap_or(false),
    }
}

pub fn inline_image_spec(
    stream: &torcular_syntax::lopdf::Stream,
    lookup: &dyn Fn(&[u8]) -> Option<PdfColorSpace>,
) -> Result<ImageSpec, String> {
    let dict = &stream.dict;
    let (width, height) = image_dimensions(None, dict, "pdf inline image")?;
    let image_mask = image_bool(None, dict, &[b"ImageMask", b"IM"]);
    let filter = image_filter_from_names(&stream.filters().unwrap_or_default());
    if image_mask {
        if image_object(None, dict, &[b"SMask"]).is_some() {
            return Err("pdf inline image /SMask is not lowered".to_string());
        }
        if image_object(None, dict, &[b"Mask"]).is_some() {
            return Err("pdf inline image mask /Mask is not lowered".to_string());
        }
        let decode = image_decode_array(None, dict)?;
        let data = stream
            .decompressed_content()
            .map_err(|error| format!("pdf inline image decode: {error}"))?;
        return decode_image_request(ImageDecodeRequest {
            width,
            height,
            bits: 1,
            space: PdfColorSpace::Gray,
            data,
            decode,
            filter,
            image_mask: true,
            mask: None,
            smask: None,
            ccitt: None,
            jbig2_globals: None,
            context: "pdf inline image mask",
        });
    }
    let bits = image_i64(None, dict, &[b"BitsPerComponent", b"BPC"]).unwrap_or(8);
    let color_space = image_object(None, dict, &[b"ColorSpace", b"CS"])
        .ok_or_else(|| "pdf inline image has no ColorSpace".to_string())?;
    let space = resolve_inline_color_space(color_space, lookup)
        .ok_or_else(|| "pdf inline image colour space is not resolved".to_string())?;
    if filter != ImageFilter::Raw {
        if image_object(None, dict, &[b"SMask"]).is_some() {
            return Err("pdf inline image /SMask is not lowered".to_string());
        }
        let mask = if let Some(object) = image_object(None, dict, &[b"Mask"]) {
            parse_mask_object(None, object, "pdf inline image")?
        } else {
            None
        };
        let bits = u8::try_from(bits).unwrap_or(8);
        let data = stream
            .decompressed_before_image_filter()
            .map_err(|error| format!("pdf inline image decode: {error}"))?;
        if device_components(&space).is_none() {
            let ccitt = (filter == ImageFilter::Ccitt).then(|| inline_ccitt_params(dict));
            return decode_image_request(ImageDecodeRequest {
                width,
                height,
                bits,
                space,
                data,
                decode: None,
                filter,
                image_mask: false,
                mask,
                smask: None,
                ccitt,
                jbig2_globals: None,
                context: "pdf inline image",
            });
        }
        let components = device_components(&space).expect("checked device space");
        let alpha = codec_alpha_mask(&space, bits, None, mask, "pdf inline image")?;
        return Ok(ImageSpec {
            width,
            height,
            components,
            filter,
            data,
            alpha,
        });
    }
    let bits =
        u8::try_from(bits).map_err(|_| "pdf inline image bit depth is invalid".to_string())?;
    let decode = image_decode_array(None, dict)?;
    let data = stream
        .decompressed_content()
        .map_err(|error| format!("pdf inline image decode: {error}"))?;
    if image_object(None, dict, &[b"SMask"]).is_some() {
        return Err("pdf inline image /SMask is not lowered".to_string());
    }
    let mask = if let Some(object) = image_object(None, dict, &[b"Mask"]) {
        parse_mask_object(None, object, "pdf inline image")?
    } else {
        None
    };
    decode_image_request(ImageDecodeRequest {
        width,
        height,
        bits,
        space,
        data,
        decode,
        filter,
        image_mask: false,
        mask,
        smask: None,
        ccitt: None,
        jbig2_globals: None,
        context: "pdf inline image",
    })
}

/// Decodes one inline image stream (`BI`/`ID`/`EI`) through a host
/// rasterizer into a straight-RGBA [`ImageSpec`].  This covers terminal
/// codecs, image masks, non-8-bit samples and non-device colour spaces that
/// the content-side inline converter cannot handle.  `None` means the caller
/// should use the existing inline path instead.
pub fn rasterizer_inline_image(
    document: &Document,
    resources: &Dictionary,
    stream: &torcular_syntax::lopdf::Stream,
    rasterizer: &dyn ImageRasterizer,
) -> Option<ImageSpec> {
    let mut defaults = DefaultColorSpaces::default();
    parse_default_color_spaces(document, resources, &mut defaults);
    let (image, _note) = image_xobject_data(document, resources, stream, &defaults)?;
    let (width, height, rgba) = rasterizer.decode(&image, 0, Bpc::Off)?;
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))?;
    if rgba.len() != expected {
        return None;
    }
    Some(rasterized_image_spec(&image, width, height, rgba))
}

pub(crate) fn rasterized_image_spec(
    image: &torcular_display::ImageData,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> ImageSpec {
    if image.image_mask {
        let mut data = Vec::with_capacity((width as usize).saturating_mul(height as usize));
        for pixel in rgba.chunks_exact(4) {
            data.push(pixel[3]);
        }
        return ImageSpec {
            width,
            height,
            components: 1,
            filter: ImageFilter::Mask,
            data,
            alpha: None,
        };
    }
    ImageSpec {
        width,
        height,
        components: 4,
        filter: ImageFilter::Raw,
        data: rgba,
        alpha: None,
    }
}


#[cfg(test)]
mod high_bit_depth_dct_tests {
    use super::*;

    const GRAY16: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x0B, 0x10, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11,
        0x00, 0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xDA, 0x00, 0x08,
        0x01, 0x01, 0x00, 0x01, 0x00, 0x00, 0x7F, 0xFF, 0xD9,
    ];

    const RGB16: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x11, 0x10, 0x00, 0x01, 0x00, 0x01, 0x03, 0x01, 0x11,
        0x00, 0x02, 0x11, 0x00, 0x03, 0x11, 0x00, 0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x01,
        0x00, 0x00, 0x1F, 0xFF, 0xD9,
    ];

    #[test]
    fn high_bit_depth_dct_samples_scale_to_raw_8_bit_components() {
        let gray = decode_dct_raw_samples(GRAY16, 1, 1, &PdfColorSpace::Gray, "test")
            .expect("16-bit gray");
        assert_eq!(gray, vec![128]);
        let rgb = decode_dct_raw_samples(RGB16, 1, 1, &PdfColorSpace::Rgb, "test")
            .expect("16-bit rgb");
        assert_eq!(rgb, vec![128, 128, 128]);
    }
}
