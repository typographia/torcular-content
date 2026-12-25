//! Compact snapshot table codecs shared by `PSPS` and `PSPC`.

use crate::ps_vm::{
    get_image_alpha, get_pattern, get_soft_mask, put_bytes, put_image_alpha_mask, put_pattern,
    put_soft_mask, put_var_len, put_var_u32, CheckpointError, CpReader, ImageFilter, ImageSpec,
    VmPattern, VmSoftMask,
};

/// Writes one image registry entry in the compact `PSPS` varint layout.
pub(super) fn put_snapshot_image(
    image: &ImageSpec,
    out: &mut Vec<u8>,
) -> Result<(), CheckpointError> {
    put_var_u32(out, image.width);
    put_var_u32(out, image.height);
    out.push(image.components);
    out.push(image.filter as u8);
    put_bytes(out, &image.data)?;
    put_image_alpha_mask(image.alpha.as_ref(), out)
}

/// Reads one image registry entry written by [`put_snapshot_image`].
pub(super) fn get_snapshot_image(reader: &mut CpReader<'_>) -> Result<ImageSpec, CheckpointError> {
    let width = reader.var_u32()?;
    let height = reader.var_u32()?;
    let components = reader.u8()?;
    let filter = ImageFilter::from_u8(reader.u8()?)
        .ok_or_else(|| CheckpointError("unknown image filter".to_string()))?;
    let data = reader.bytes()?;
    let alpha = get_image_alpha(reader)?;
    Ok(ImageSpec {
        width,
        height,
        components,
        filter,
        data,
        alpha,
    })
}

pub(super) fn put_snapshot_patterns(
    patterns: &[(u32, VmPattern)],
    out: &mut Vec<u8>,
) -> Result<(), CheckpointError> {
    put_var_len(out, patterns.len())?;
    for (id, pattern) in patterns {
        put_var_u32(out, *id);
        put_pattern(pattern, out)?;
    }
    Ok(())
}

pub(super) fn get_snapshot_patterns(
    reader: &mut CpReader<'_>,
    bytes_len: usize,
    label: &str,
) -> Result<Vec<(u32, VmPattern)>, CheckpointError> {
    let count = reader.var_u32()? as usize;
    if count > bytes_len {
        return Err(CheckpointError(format!(
            "{label} tiling pattern table is invalid"
        )));
    }
    let mut patterns = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let id = reader.var_u32()?;
        patterns.push((id, get_pattern(reader)?));
    }
    Ok(patterns)
}

pub(super) fn put_snapshot_soft_masks(
    masks: &[(u32, VmSoftMask)],
    out: &mut Vec<u8>,
) -> Result<(), CheckpointError> {
    put_var_len(out, masks.len())?;
    for (id, mask) in masks {
        put_var_u32(out, *id);
        put_soft_mask(mask, out)?;
    }
    Ok(())
}

pub(super) fn get_snapshot_soft_masks(
    reader: &mut CpReader<'_>,
    bytes_len: usize,
    label: &str,
) -> Result<Vec<(u32, VmSoftMask)>, CheckpointError> {
    let count = reader.var_u32()? as usize;
    if count > bytes_len {
        return Err(CheckpointError(format!(
            "{label} soft mask table is invalid"
        )));
    }
    let mut masks = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let id = reader.var_u32()?;
        masks.push((id, get_soft_mask(reader)?));
    }
    Ok(masks)
}
