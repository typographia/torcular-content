//! `/ICCBased` profile extraction for VM colour spaces, groups and images.

use std::collections::BTreeMap;
use std::sync::Arc;

use torcular_display::ShadingData;
use torcular_syntax::lopdf::{Dictionary, Object};
use torcular_syntax::Document;

use super::super::VmIccProfile;
use super::deref;

fn profile_from_stream(document: &Document, object: &Object) -> Option<VmIccProfile> {
    profile_from_stream_object(document, deref(document, object).as_stream().ok()?)
}

fn profile_from_stream_object(
    document: &Document,
    stream: &torcular_syntax::lopdf::Stream,
) -> Option<VmIccProfile> {
    let components = stream
        .dict
        .get_deref(b"N", document)
        .ok()
        .and_then(|value| value.as_i64().ok())
        .and_then(|value| u8::try_from(value).ok())?;
    if !matches!(components, 1 | 3 | 4) {
        return None;
    }
    let data = stream
        .get_plain_content()
        .or_else(|_| stream.decompressed_content())
        .ok()?;
    Some(VmIccProfile::parse(components, Arc::from(data)))
}

fn resolve_with_lookup(
    document: &Document,
    object: &Object,
    profiles: Option<&BTreeMap<Vec<u8>, VmIccProfile>>,
    entries: Option<&Dictionary>,
    depth: u8,
) -> Option<VmIccProfile> {
    if depth > 8 {
        return None;
    }
    let resolved = deref(document, object);
    match resolved {
        Object::Name(name) => {
            if let Some(profiles) = profiles {
                return profiles.get(name.as_slice()).cloned();
            }
            let entries = entries?;
            let entry = entries.get_deref(name.as_slice(), document).ok()?;
            resolve_with_lookup(document, entry, None, Some(entries), depth + 1)
        }
        Object::Array(items) => {
            let kind = items
                .first()
                .and_then(|item| deref(document, item).as_name().ok())?;
            match kind {
                b"ICCBased" => profile_from_stream(document, items.get(1)?),
                b"Indexed" | b"I" => {
                    resolve_with_lookup(document, items.get(1)?, profiles, entries, depth + 1)
                }
                b"Separation" | b"DeviceN" => {
                    resolve_with_lookup(document, items.get(2)?, profiles, entries, depth + 1)
                }
                b"Pattern" => items.get(1).and_then(|base| {
                    resolve_with_lookup(document, base, profiles, entries, depth + 1)
                }),
                _ => None,
            }
        }
        Object::Stream(stream) => profile_from_stream_object(document, stream),
        _ => None,
    }
}

/// Extracts the `/ICCBased` profile behind a direct colour-space object.
pub(crate) fn profile_from_space(
    document: &Document,
    object: &Object,
    depth: u8,
) -> Option<VmIccProfile> {
    resolve_with_lookup(document, object, None, None, depth)
}

/// Extracts a profile from an object whose named colour spaces resolve
/// through the provided name-to-profile table.
pub(crate) fn profile_from_space_with_map(
    document: &Document,
    object: &Object,
    profiles: &BTreeMap<Vec<u8>, VmIccProfile>,
) -> Option<VmIccProfile> {
    resolve_with_lookup(document, object, Some(profiles), None, 0)
}

/// Extracts a profile from an object whose named colour spaces resolve
/// through a raw `/ColorSpace` resource dictionary.
pub(crate) fn profile_from_space_with_entries(
    document: &Document,
    object: &Object,
    entries: Option<&Dictionary>,
) -> Option<VmIccProfile> {
    resolve_with_lookup(document, object, None, entries, 0)
}

/// Extracts the profile carried by an inline image's `/ColorSpace` operand,
/// which is either a direct array or a resource name.
pub(crate) fn profile_from_inline_space(
    object: &Object,
    lookup: &dyn Fn(&[u8]) -> Option<VmIccProfile>,
) -> Option<VmIccProfile> {
    match object {
        Object::Name(name) => lookup(name.as_slice()),
        Object::Array(items) => {
            let kind = items.first()?.as_name().ok()?;
            match kind {
                b"ICCBased" => {
                    let stream = items.get(1)?.as_stream().ok()?;
                    let components = stream
                        .dict
                        .get(b"N")
                        .ok()
                        .and_then(|value| value.as_i64().ok())
                        .and_then(|value| u8::try_from(value).ok())?;
                    if !matches!(components, 1 | 3 | 4) {
                        return None;
                    }
                    let data = stream
                        .get_plain_content()
                        .or_else(|_| stream.decompressed_content())
                        .ok()?;
                    Some(VmIccProfile::parse(components, Arc::from(data)))
                }
                b"Indexed" | b"I" => profile_from_inline_space(items.get(1)?, lookup),
                b"Separation" | b"DeviceN" => profile_from_inline_space(items.get(2)?, lookup),
                b"Pattern" => items
                    .get(1)
                    .and_then(|base| profile_from_inline_space(base, lookup)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Colour metadata collected by the PDF resource builder for one shading.
#[derive(Clone, Debug, Default)]
pub(crate) struct PdfShadingInkMeta {
    pub icc: Option<VmIccProfile>,
    pub cmyk_stops: Option<Vec<[f32; 4]>>,
    pub cmyk_background: Option<[f32; 4]>,
    pub cmyk_pixels: Option<Vec<u8>>,
    pub source_profile: Option<VmIccProfile>,
    pub source_stops: Option<Vec<[f32; 4]>>,
    pub source_background: Option<[f32; 4]>,
    pub source_pixels: Option<Vec<u8>>,
}

impl PdfShadingInkMeta {
    pub(crate) fn from_shading_data(
        document: &Document,
        dict: &Dictionary,
        data: &ShadingData,
        profiles: &BTreeMap<Vec<u8>, VmIccProfile>,
    ) -> Self {
        let icc = dict
            .get_opt(b"ColorSpace")
            .and_then(|object| profile_from_space_with_map(document, object, profiles));
        let source_profile = match (&icc, &data.source) {
            (Some(icc), Some(source)) => icc
                .profile()
                .filter(|profile| *profile == source.profile)
                .map(|_| icc.clone()),
            _ => None,
        };
        let source = data.source.as_ref();
        Self {
            icc,
            cmyk_stops: data.cmyk_stops.as_deref().map(|stops| stops.to_vec()),
            cmyk_background: data.cmyk_background,
            cmyk_pixels: data.cmyk_pixels.as_deref().map(|pixels| pixels.to_vec()),
            source_profile,
            source_stops: source.map(|source| source.stops.as_ref().clone()),
            source_background: source.and_then(|source| source.background),
            source_pixels: source.and_then(|source| {
                source.pixels.as_deref().map(|pixels| pixels.to_vec())
            }),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.icc.is_none()
            && self.cmyk_stops.is_none()
            && self.cmyk_background.is_none()
            && self.cmyk_pixels.is_none()
            && self.source_profile.is_none()
    }
}
