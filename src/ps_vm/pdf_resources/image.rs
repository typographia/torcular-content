use std::collections::BTreeMap;

use torcular_display::{Bpc, ImageRasterizer};
use torcular_syntax::lopdf::{Dictionary, Object, Stream};
use torcular_syntax::Document;

use super::{deref, number, resolve_color_space, resolve_inline_color_space, PdfColorSpace};
use crate::interp::{image_xobject_data, parse_default_color_spaces, DefaultColorSpaces};
use crate::ps_vm::{ImageFilter, ImageSpec};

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
        .ok_or_else(|| format!("pdf {context} has no Width"))?;
    let height = image_i64(document, dict, &[b"Height", b"H"])
        .ok_or_else(|| format!("pdf {context} has no Height"))?;
    if width <= 0 || height <= 0 {
        return Err(format!(
            "pdf {context} has invalid dimensions {width}x{height}"
        ));
    }
    let width = u32::try_from(width).map_err(|_| format!("pdf {context} Width is too large"))?;
    let height = u32::try_from(height).map_err(|_| format!("pdf {context} Height is too large"))?;
    Ok((width, height))
}

fn image_decode_array(
    document: Option<&Document>,
    dict: &Dictionary,
) -> Result<Option<Vec<f32>>, String> {
    let Some(object) = image_object(document, dict, &[b"Decode", b"D"]) else {
        return Ok(None);
    };
    let resolved = match document {
        Some(document) => deref(document, object),
        None => object,
    };
    let Object::Array(array) = resolved else {
        return Err("pdf image /Decode must be an array".to_string());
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
            _ => return Err("pdf image /Decode entries must be numbers".to_string()),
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
            "pdf {context} uses {bits} bits per component; supported values are 1, 2, 4, 8 and 16"
        ));
    }
    let source_components = space.components();
    if source_components == 0 {
        return Err(format!("pdf {context} colour space has no components"));
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| format!("pdf {context} dimensions overflow"))?;
    let row_bits = (width as usize)
        .checked_mul(source_components)
        .and_then(|value| value.checked_mul(bits as usize))
        .ok_or_else(|| format!("pdf {context} row size overflow"))?;
    let row_bytes = row_bits.div_ceil(8);
    let needed = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| format!("pdf {context} sample size overflow"))?;
    if data.len() < needed {
        return Err(format!(
            "pdf {context} data is {} bytes, expected at least {needed}",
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
                    "pdf {context} colour space does not reduce to a device space"
                ));
            };
            if let Some(existing) = output_components {
                if existing != count as usize {
                    return Err(format!(
                        "pdf {context} colour conversion has inconsistent arity"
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
        .ok_or_else(|| format!("pdf {context} dimensions overflow"))?;
    let needed = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| format!("pdf {context} mask size overflow"))?;
    if data.len() < needed {
        return Err(format!(
            "pdf {context} data is {} bytes, expected at least {needed}",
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
    })
}

fn has_smask(document: &Document, dict: &Dictionary) -> bool {
    matches!(dict.get_deref(b"SMask", document), Ok(object) if !matches!(object, Object::Null))
}

fn apply_smask(
    document: &Document,
    dict: &Dictionary,
    spec: ImageSpec,
    color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
) -> Result<ImageSpec, String> {
    let object = dict
        .get_deref(b"SMask", document)
        .map_err(|_| "pdf image /SMask is missing".to_string())?;
    let smask = match object {
        Object::Null => return Ok(spec),
        Object::Stream(smask) => smask,
        _ => return Err("pdf image /SMask is not a stream".to_string()),
    };
    let sdict = &smask.dict;
    if matches!(sdict.get_deref(b"Matte", document), Ok(object) if !matches!(object, Object::Null))
    {
        return Err("pdf image /SMask with /Matte is not lowered without a rasterizer".to_string());
    }
    if image_bool(Some(document), sdict, &[b"ImageMask", b"IM"]) {
        return Err("pdf /SMask image mask stencil is not lowered".to_string());
    }
    let filter = image_filter_from_names(&smask.filters().unwrap_or_default());
    if filter != ImageFilter::Raw {
        return Err(format!(
            "pdf image /SMask with {filter:?} codec is not lowered without a rasterizer"
        ));
    }
    let (smask_width, smask_height) = image_dimensions(Some(document), sdict, "image /SMask")?;
    let bits = image_i64(Some(document), sdict, &[b"BitsPerComponent", b"BPC"]).unwrap_or(8);
    let bits =
        u8::try_from(bits).map_err(|_| "pdf image /SMask bit depth is invalid".to_string())?;
    let space = match image_object(Some(document), sdict, &[b"ColorSpace", b"CS"]) {
        Some(object) => image_space(document, object, color_spaces)
            .ok_or_else(|| "pdf image /SMask colour space is not resolved".to_string())?,
        None => PdfColorSpace::Gray,
    };
    if !matches!(space, PdfColorSpace::Gray) {
        return Err("pdf image /SMask requires a DeviceGray colour space".to_string());
    }
    let decode = image_decode_array(Some(document), sdict)?;
    let data = smask
        .decompressed_content()
        .map_err(|error| format!("pdf image /SMask decode: {error}"))?;
    let alpha = if bits == 8 && decode.is_none() {
        convert_raw_samples(
            i64::from(smask_width),
            i64::from(smask_height),
            &space,
            data,
            "image /SMask",
        )?
    } else {
        convert_sampled_image(
            smask_width,
            smask_height,
            bits,
            &space,
            &data,
            decode.as_deref(),
            "image /SMask",
        )?
    };
    let smask_width = smask_width as usize;
    let smask_height = smask_height as usize;
    let alpha_data = &alpha.data;
    let pixels = (spec.width as usize)
        .checked_mul(spec.height as usize)
        .ok_or_else(|| "pdf image /SMask dimensions overflow".to_string())?;
    let mut out = Vec::with_capacity(pixels.saturating_mul(4));
    let sample_alpha = |x: usize, y: usize| -> u8 {
        let sx = (x * smask_width / spec.width as usize).min(smask_width - 1);
        let sy = (y * smask_height / spec.height as usize).min(smask_height - 1);
        alpha_data
            .get(sy * smask_width + sx)
            .copied()
            .unwrap_or(255)
    };
    match spec.components {
        1 => {
            if spec.data.len() < pixels {
                return Err("pdf image base samples are shorter than its dimensions".to_string());
            }
            for y in 0..spec.height as usize {
                for x in 0..spec.width as usize {
                    let gray = spec.data[y * spec.width as usize + x];
                    out.extend_from_slice(&[gray, gray, gray, sample_alpha(x, y)]);
                }
            }
        }
        3 => {
            if spec.data.len() < pixels.saturating_mul(3) {
                return Err("pdf image base samples are shorter than its dimensions".to_string());
            }
            for y in 0..spec.height as usize {
                for x in 0..spec.width as usize {
                    let index = (y * spec.width as usize + x) * 3;
                    out.extend_from_slice(&[
                        spec.data[index],
                        spec.data[index + 1],
                        spec.data[index + 2],
                        sample_alpha(x, y),
                    ]);
                }
            }
        }
        other => {
            return Err(format!(
                "pdf image /SMask on a {other}-component base image is not lowered without a rasterizer"
            ))
        }
    }
    Ok(ImageSpec {
        width: spec.width,
        height: spec.height,
        components: 4,
        filter: ImageFilter::Raw,
        data: out,
    })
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
            "pdf {context} data is {} bytes, expected {expected}",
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
                "pdf {context} colour space does not reduce to a device space"
            ));
        };
        if let Some(existing) = output_components {
            if existing != count as usize {
                return Err(format!(
                    "pdf {context} colour conversion has inconsistent arity"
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
    })
}

#[cold]
fn colour_conversion_error(context: &str, error: String) -> String {
    format!("pdf {context} colour conversion: {error}")
}

fn image_spec_result(
    document: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
) -> Result<ImageSpec, String> {
    let dict = &stream.dict;
    let (width, height) = image_dimensions(Some(document), dict, "image XObject")?;
    let image_mask = image_bool(Some(document), dict, &[b"ImageMask", b"IM"]);
    let bits = image_i64(Some(document), dict, &[b"BitsPerComponent", b"BPC"]).unwrap_or(8);
    let filter = image_filter_from_names(&stream.filters().unwrap_or_default());
    if image_mask {
        if filter != ImageFilter::Raw {
            return Err(format!(
                "pdf image mask with {filter:?} codec is not lowered without a rasterizer"
            ));
        }
        if has_smask(document, dict) {
            return Err("pdf image mask /SMask is not lowered".to_string());
        }
        let decode = image_decode_array(Some(document), dict)?;
        let data = stream
            .decompressed_content()
            .map_err(|error| format!("pdf image mask decode: {error}"))?;
        return convert_raw_mask(width, height, &data, decode.as_deref(), "image mask");
    }
    let color_space = image_object(Some(document), dict, &[b"ColorSpace", b"CS"])
        .ok_or_else(|| "pdf image has no ColorSpace".to_string())?;
    let space = image_space(document, color_space, color_spaces)
        .ok_or_else(|| "pdf image colour space is not resolved".to_string())?;
    if filter != ImageFilter::Raw {
        let components = device_components(&space).ok_or_else(|| {
            format!("pdf image with {filter:?} codec needs a device colour space")
        })?;
        if has_smask(document, dict) {
            return Err(
                "pdf image /SMask with an image codec is not lowered without a rasterizer"
                    .to_string(),
            );
        }
        let data = stream
            .decompressed_before_image_filter()
            .map_err(|error| format!("pdf image codec decode: {error}"))?;
        return Ok(ImageSpec {
            width,
            height,
            components,
            filter,
            data,
        });
    }
    let bits = u8::try_from(bits).map_err(|_| "pdf image bit depth is invalid".to_string())?;
    let decode = image_decode_array(Some(document), dict)?;
    let data = stream
        .decompressed_content()
        .map_err(|error| format!("pdf image decode: {error}"))?;
    let mut spec = if bits == 8 && decode.is_none() {
        convert_raw_samples(
            i64::from(width),
            i64::from(height),
            &space,
            data,
            "image XObject",
        )?
    } else {
        convert_sampled_image(
            width,
            height,
            bits,
            &space,
            &data,
            decode.as_deref(),
            "image XObject",
        )?
    };
    if has_smask(document, dict) {
        spec = apply_smask(document, dict, spec, color_spaces)?;
    }
    Ok(spec)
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
/// 16-bit samples and `/Decode`.  DCT/JPX/CCITT/JBIG2 payloads are passed
/// through untouched and require a device colour space.  `/ImageMask true`
/// produces an [`ImageFilter::Mask`] stencil with 8-bit coverage.
pub fn inline_image_spec(
    stream: &torcular_syntax::lopdf::Stream,
    lookup: &dyn Fn(&[u8]) -> Option<PdfColorSpace>,
) -> Result<ImageSpec, String> {
    let dict = &stream.dict;
    let (width, height) = image_dimensions(None, dict, "inline image")?;
    let image_mask = image_bool(None, dict, &[b"ImageMask", b"IM"]);
    let filter = image_filter_from_names(&stream.filters().unwrap_or_default());
    if image_mask {
        if filter != ImageFilter::Raw {
            return Err(format!(
                "pdf inline image mask with {filter:?} codec is not lowered without a rasterizer"
            ));
        }
        if image_object(None, dict, &[b"SMask"]).is_some() {
            return Err("pdf inline image /SMask is not lowered".to_string());
        }
        let decode = image_decode_array(None, dict)?;
        let data = stream
            .decompressed_content()
            .map_err(|error| format!("pdf inline image decode: {error}"))?;
        return convert_raw_mask(width, height, &data, decode.as_deref(), "inline image mask");
    }
    let bits = image_i64(None, dict, &[b"BitsPerComponent", b"BPC"]).unwrap_or(8);
    let color_space = image_object(None, dict, &[b"ColorSpace", b"CS"])
        .ok_or_else(|| "pdf inline image has no ColorSpace".to_string())?;
    let space = resolve_inline_color_space(color_space, lookup)
        .ok_or_else(|| "pdf inline image colour space is not resolved".to_string())?;
    if filter != ImageFilter::Raw {
        let components = device_components(&space).ok_or_else(|| {
            "pdf inline image with an image filter needs a device colour space".to_string()
        })?;
        if image_object(None, dict, &[b"SMask"]).is_some() {
            return Err("pdf inline image /SMask is not lowered".to_string());
        }
        let data = stream
            .decompressed_before_image_filter()
            .map_err(|error| format!("pdf inline image decode: {error}"))?;
        return Ok(ImageSpec {
            width,
            height,
            components,
            filter,
            data,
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
    if bits == 8 && decode.is_none() {
        convert_raw_samples(
            i64::from(width),
            i64::from(height),
            &space,
            data,
            "inline image",
        )
    } else {
        convert_sampled_image(
            width,
            height,
            bits,
            &space,
            &data,
            decode.as_deref(),
            "inline image",
        )
    }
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
    Some(ImageSpec {
        width,
        height,
        components: 4,
        filter: ImageFilter::Raw,
        data: rgba,
    })
}
