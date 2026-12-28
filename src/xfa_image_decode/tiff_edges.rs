use super::*;
use std::io::Cursor;
use tiff::tags::Tag;

pub(super) fn tiff_icc(decoder: &mut tiff::decoder::Decoder<Cursor<&[u8]>>) -> Option<Vec<u8>> {
    decoder
        .get_tag(Tag::IccProfile)
        .ok()
        .and_then(|value| value.into_u8_vec().ok())
        .filter(|profile| profile.len() >= 20)
}

pub(super) fn decode_tiff_planar(
    data: &[u8],
    decoder: &mut tiff::decoder::Decoder<Cursor<&[u8]>>,
    color: tiff::ColorType,
    width: u32,
    height: u32,
    dpi: f64,
    icc: Option<Vec<u8>>,
) -> Result<Option<DecodedImage>, String> {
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
        tiff::ColorType::Gray(8) => (true, planes.swap_remove(0), None),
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
        icc,
    }))
}

pub(super) fn decode_tiff_fill_order2(
    data: &[u8],
    decoder: &mut tiff::decoder::Decoder<Cursor<&[u8]>>,
    color: tiff::ColorType,
    width: u32,
    height: u32,
    dpi: f64,
    icc: Option<Vec<u8>>,
) -> Result<Option<DecodedImage>, String> {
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
        tiff::ColorType::Gray(16) => {
            checked_pixels(width, height, 2)?;
            if raw.len() < pixels * 2 {
                return Err("TIFF FillOrder 2 gray16 data is truncated; image skipped".to_string());
            }
            let little = data.first_chunk::<2>() == Some(b"II");
            let values: Vec<u16> = raw[..pixels * 2]
                .chunks_exact(2)
                .map(|pair| {
                    if little {
                        u16::from_le_bytes([pair[0], pair[1]])
                    } else {
                        u16::from_be_bytes([pair[0], pair[1]])
                    }
                })
                .collect();
            (true, high_bytes(&values), None)
        }
        tiff::ColorType::RGB(16) => {
            checked_pixels(width, height, 6)?;
            if raw.len() < pixels * 6 {
                return Err("TIFF FillOrder 2 rgb16 data is truncated; image skipped".to_string());
            }
            let little = data.first_chunk::<2>() == Some(b"II");
            let mut rgb = Vec::with_capacity(pixels * 3);
            for pixel in raw[..pixels * 6].chunks_exact(6) {
                for pair in pixel.chunks_exact(2) {
                    let value = if little {
                        u16::from_le_bytes([pair[0], pair[1]])
                    } else {
                        u16::from_be_bytes([pair[0], pair[1]])
                    };
                    rgb.push((value >> 8) as u8);
                }
            }
            (false, rgb, None)
        }
        tiff::ColorType::CMYK(8) => {
            checked_pixels(width, height, 3)?;
            if raw.len() < pixels * 4 {
                return Err("TIFF FillOrder 2 CMYK data is truncated; image skipped".to_string());
            }
            (false, cmyk_to_rgb(&raw[..pixels * 4], 4), None)
        }
        tiff::ColorType::GrayA(8) => {
            checked_pixels(width, height, 2)?;
            if raw.len() < pixels * 2 {
                return Err("TIFF FillOrder 2 GrayA data is truncated; image skipped".to_string());
            }
            let (samples, alpha) = split_gray_alpha(raw[..pixels * 2].to_vec());
            (true, samples, alpha)
        }
        tiff::ColorType::RGBA(8) => {
            checked_pixels(width, height, 4)?;
            if raw.len() < pixels * 4 {
                return Err("TIFF FillOrder 2 RGBA data is truncated; image skipped".to_string());
            }
            let (samples, alpha) = split_rgba(raw[..pixels * 4].to_vec());
            (false, samples, alpha)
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
        icc,
    }))
}
