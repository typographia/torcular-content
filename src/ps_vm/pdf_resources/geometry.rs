//! Shared PDF form geometry helpers.

use super::*;

pub(crate) fn stream_for<'a>(
    document: &'a Document,
    object: &'a Object,
) -> Option<&'a torcular_syntax::lopdf::Stream> {
    match deref(document, object) {
        Object::Stream(stream) => Some(stream),
        _ => None,
    }
}

pub(crate) fn matrix_from_stream(stream: &torcular_syntax::lopdf::Stream) -> Option<[f32; 6]> {
    let values = stream.dict.get(b"Matrix").ok()?.as_array().ok()?;
    if values.len() != 6 {
        return None;
    }
    let mut matrix = [0.0f32; 6];
    for (slot, value) in matrix.iter_mut().zip(values.iter()) {
        *slot = number("Matrix", value).ok()?;
    }
    Some(matrix)
}

pub(crate) fn bbox_from_stream(stream: &torcular_syntax::lopdf::Stream) -> Option<[f32; 4]> {
    let values = stream.dict.get(b"BBox").ok()?.as_array().ok()?;
    if values.len() != 4 {
        return None;
    }
    let mut bbox = [0.0f32; 4];
    for (slot, value) in bbox.iter_mut().zip(values.iter()) {
        *slot = number("BBox", value).ok()?;
    }
    Some(bbox)
}
