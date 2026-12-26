//! Colour/group metadata carried by VM resources and page content.
//!
//! The VM resource tables (`ImageSpec`, `VmShading`, `VmPattern`,
//! `VmSoftMask`) stay compact; colour-space profiles, CMYK source samples and
//! group intent/BPC metadata are stored here and referenced by numeric ids
//! from host commands and resource snapshots.

use std::collections::BTreeMap;
use std::sync::Arc;

use torcular_display::{cmyk_icc, icc, IccProfile, RgbProfile};

use super::{put_bytes, put_u32, put_var_len, put_var_u32, CheckpointError, CpReader};

/// A parsed ICC profile together with the raw stream bytes needed to
/// serialize it in `PSVC`, `PSPS` and `PSPC` payloads.
#[derive(Clone, Debug)]
pub struct VmIccProfile {
    pub components: u8,
    pub data: Arc<[u8]>,
    profile: Option<Arc<IccProfile>>,
}

impl PartialEq for VmIccProfile {
    fn eq(&self, other: &Self) -> bool {
        self.components == other.components && self.data == other.data
    }
}

impl VmIccProfile {
    /// Parses an ICC profile, retaining the raw bytes even when the profile
    /// is unsupported so a round trip preserves it for a later consumer.
    pub fn parse(components: u8, data: Arc<[u8]>) -> Self {
        let profile = match components {
            1 => icc::GrayTransform::parse(&data).map(|transform| IccProfile::Gray(transform)),
            3 => {
                if let Some(lut) = cmyk_icc::RgbLutTransform::parse(&data) {
                    if lut.has_forward() {
                        Some(IccProfile::Rgb(RgbProfile::Lut(lut)))
                    } else {
                        icc::IccTransform::parse(&data)
                            .map(|transform| IccProfile::Rgb(RgbProfile::Matrix(transform)))
                    }
                } else {
                    icc::IccTransform::parse(&data)
                        .map(|transform| IccProfile::Rgb(RgbProfile::Matrix(transform)))
                }
            }
            4 => cmyk_icc::CmykIccTransform::parse(&data).map(IccProfile::Cmyk),
            _ => None,
        };
        Self {
            components,
            data,
            profile: profile.map(Arc::new),
        }
    }

    /// The parsed profile, when the raw bytes form a supported profile.
    #[must_use]
    pub fn profile(&self) -> Option<Arc<IccProfile>> {
        self.profile.clone()
    }
}

/// The intent/BPC-sensitive source components of a shading.
#[derive(Clone, Debug, PartialEq)]
pub struct VmShadingSource {
    pub profile: u32,
    pub stops: Vec<[f32; 4]>,
    pub background: Option<[f32; 4]>,
    pub pixels: Option<Vec<u8>>,
}

/// Colour metadata attached to one VM shading id.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VmShadingMetadata {
    /// Profile id for the shading's `/ICCBased` colour space (0 = device).
    pub icc: u32,
    pub cmyk_stops: Option<Vec<[f32; 4]>>,
    pub cmyk_background: Option<[f32; 4]>,
    pub cmyk_pixels: Option<Vec<u8>>,
    pub source: Option<VmShadingSource>,
}

impl VmShadingMetadata {
    /// Whether any group ink metadata (CMYK samples or ICC profile) is set.
    #[must_use]
    pub fn has_ink_metadata(&self) -> bool {
        self.icc != 0
            || self.cmyk_stops.is_some()
            || self.cmyk_background.is_some()
            || self.cmyk_pixels.is_some()
            || self.source.is_some()
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.has_ink_metadata()
    }
}

/// Colour metadata attached to one VM image id.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VmImageMetadata {
    /// Profile id for an `/ICCBased` image colour space (0 = device).
    pub icc: u32,
}

impl VmImageMetadata {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.icc == 0
    }
}

/// Page-level colour metadata shared by the lowering, VM resource tables and
/// serialized page content.  Profile ids are 1-based indexes into `profiles`;
/// 0 means no profile (a device colour space).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VmPageMetadata {
    profiles: Vec<VmIccProfile>,
    shadings: BTreeMap<u32, VmShadingMetadata>,
    images: BTreeMap<u32, VmImageMetadata>,
}

impl VmPageMetadata {
    /// Interns a profile and returns its 1-based id.
    pub fn add_profile(&mut self, profile: VmIccProfile) -> u32 {
        if let Some(index) = self.profiles.iter().position(|entry| *entry == profile) {
            return index as u32 + 1;
        }
        if self.profiles.len() >= u32::MAX as usize {
            return 0;
        }
        self.profiles.push(profile);
        self.profiles.len() as u32
    }

    /// Returns the id of an already-interned profile value, if present.
    #[must_use]
    pub fn profile_id(&self, profile: &VmIccProfile) -> Option<u32> {
        self.profiles
            .iter()
            .position(|entry| entry == profile)
            .map(|index| index as u32 + 1)
    }

    #[must_use]
    pub fn profile_entry(&self, id: u32) -> Option<&VmIccProfile> {
        id.checked_sub(1)
            .and_then(|index| self.profiles.get(index as usize))
    }

    #[must_use]
    pub fn profile(&self, id: u32) -> Option<Arc<IccProfile>> {
        self.profile_entry(id).and_then(VmIccProfile::profile)
    }

    #[must_use]
    pub fn profiles(&self) -> &[VmIccProfile] {
        &self.profiles
    }

    #[must_use]
    pub fn shadings(&self) -> &BTreeMap<u32, VmShadingMetadata> {
        &self.shadings
    }

    #[must_use]
    pub fn shading(&self, id: u32) -> Option<&VmShadingMetadata> {
        self.shadings.get(&id)
    }

    pub fn set_shading(&mut self, id: u32, meta: VmShadingMetadata) {
        if meta.is_empty() {
            self.shadings.remove(&id);
        } else {
            self.shadings.insert(id, meta);
        }
    }

    #[must_use]
    pub fn images(&self) -> &BTreeMap<u32, VmImageMetadata> {
        &self.images
    }

    #[must_use]
    pub fn image(&self, id: u32) -> Option<&VmImageMetadata> {
        self.images.get(&id)
    }

    pub fn set_image(&mut self, id: u32, meta: VmImageMetadata) {
        if meta.is_empty() {
            self.images.remove(&id);
        } else {
            self.images.insert(id, meta);
        }
    }

    /// A profile-only copy for a child lowering VM (tiling pattern, soft mask
    /// cell): new profiles append after the parent's shared prefix so ids stay
    /// consistent when merged back.
    pub(crate) fn child_profiles(&self) -> Self {
        Self {
            profiles: self.profiles.clone(),
            shadings: BTreeMap::new(),
            images: BTreeMap::new(),
        }
    }

    /// Merges metadata collected by a child lowering VM.  Profile ids are
    /// aligned by construction; resource maps are merged by id.
    pub(crate) fn merge_child(&mut self, child: Self) {
        if child.profiles.len() > self.profiles.len() {
            self.profiles
                .extend(child.profiles.into_iter().skip(self.profiles.len()));
        }
        for (id, meta) in child.shadings {
            self.shadings.entry(id).or_insert(meta);
        }
        for (id, meta) in child.images {
            self.images.entry(id).or_insert(meta);
        }
    }

    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        let profiles = self
            .profiles
            .iter()
            .map(|profile| profile.data.len() + 16)
            .sum::<usize>();
        let shadings = self
            .shadings
            .values()
            .map(|meta| {
                std::mem::size_of::<VmShadingMetadata>()
                    + meta.cmyk_stops.as_ref().map_or(0, |stops| stops.len() * 16)
                    + meta.cmyk_pixels.as_ref().map_or(0, |pixels| pixels.len())
                    + meta.source.as_ref().map_or(0, |source| {
                        std::mem::size_of::<VmShadingSource>()
                            + source.stops.len() * 16
                            + source.pixels.as_ref().map_or(0, |pixels| pixels.len())
                    })
            })
            .sum::<usize>();
        profiles
            + shadings
            + self.images.len() * std::mem::size_of::<VmImageMetadata>()
            + self.shadings.len() * 12
            + self.images.len() * 8
    }
}

fn put_finite_f32(value: f32, out: &mut Vec<u8>, label: &str) -> Result<(), CheckpointError> {
    if !value.is_finite() {
        return Err(CheckpointError(format!("{label} is not finite")));
    }
    put_u32(out, value.to_bits());
    Ok(())
}

fn get_finite_f32(reader: &mut CpReader<'_>, label: &str) -> Result<f32, CheckpointError> {
    let value = f32::from_bits(reader.u32()?);
    if !value.is_finite() {
        return Err(CheckpointError(format!("{label} is not finite")));
    }
    Ok(value)
}

fn put_optional_f32s(
    values: Option<&[f32; 4]>,
    out: &mut Vec<u8>,
    label: &str,
) -> Result<(), CheckpointError> {
    match values {
        Some(values) => {
            out.push(1);
            for value in values {
                put_finite_f32(*value, out, label)?;
            }
        }
        None => out.push(0),
    }
    Ok(())
}

fn get_optional_f32s(
    reader: &mut CpReader<'_>,
    label: &str,
) -> Result<Option<[f32; 4]>, CheckpointError> {
    match reader.u8()? {
        0 => Ok(None),
        1 => {
            let mut values = [0.0f32; 4];
            for value in &mut values {
                *value = get_finite_f32(reader, label)?;
            }
            Ok(Some(values))
        }
        _ => Err(CheckpointError(format!("{label} flag is invalid"))),
    }
}

fn put_stops(stops: &[[f32; 4]], out: &mut Vec<u8>, label: &str) -> Result<(), CheckpointError> {
    put_var_len(out, stops.len())?;
    for stop in stops {
        for value in stop {
            put_finite_f32(*value, out, label)?;
        }
    }
    Ok(())
}

fn get_stops(
    reader: &mut CpReader<'_>,
    bound: usize,
    label: &str,
) -> Result<Vec<[f32; 4]>, CheckpointError> {
    let count = reader.var_len()?;
    if count > bound.saturating_sub(reader.pos) / 16 {
        return Err(CheckpointError(format!("{label} stop table is invalid")));
    }
    let mut stops = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let mut stop = [0.0f32; 4];
        for value in &mut stop {
            *value = get_finite_f32(reader, label)?;
        }
        stops.push(stop);
    }
    Ok(stops)
}

fn put_optional_bytes(bytes: Option<&[u8]>, out: &mut Vec<u8>) -> Result<(), CheckpointError> {
    match bytes {
        Some(bytes) => {
            out.push(1);
            put_bytes(out, bytes)?;
        }
        None => out.push(0),
    }
    Ok(())
}

fn get_optional_bytes(reader: &mut CpReader<'_>) -> Result<Option<Vec<u8>>, CheckpointError> {
    match reader.u8()? {
        0 => Ok(None),
        1 => Ok(Some(reader.bytes()?)),
        _ => Err(CheckpointError(
            "metadata byte payload flag is invalid".to_string(),
        )),
    }
}

fn put_profile(profile: &VmIccProfile, out: &mut Vec<u8>) -> Result<(), CheckpointError> {
    if !matches!(profile.components, 1 | 3 | 4) {
        return Err(CheckpointError(
            "metadata ICC profile component count is invalid".to_string(),
        ));
    }
    out.push(profile.components);
    put_bytes(out, &profile.data)
}

fn get_profile(
    reader: &mut CpReader<'_>,
    bound: usize,
) -> Result<VmIccProfile, CheckpointError> {
    let components = reader.u8()?;
    if !matches!(components, 1 | 3 | 4) {
        return Err(CheckpointError(
            "metadata ICC profile component count is invalid".to_string(),
        ));
    }
    let data = reader.bytes()?;
    if reader.pos > bound {
        return Err(CheckpointError(
            "metadata ICC profile exceeds blob".to_string(),
        ));
    }
    Ok(VmIccProfile::parse(components, Arc::from(data)))
}

fn put_shading_metadata(
    meta: &VmShadingMetadata,
    out: &mut Vec<u8>,
) -> Result<(), CheckpointError> {
    let mut flags = 0u8;
    if meta.cmyk_stops.is_some() {
        flags |= 1;
    }
    if meta.cmyk_background.is_some() {
        flags |= 2;
    }
    if meta.cmyk_pixels.is_some() {
        flags |= 4;
    }
    if meta.source.is_some() {
        flags |= 8;
    }
    out.push(flags);
    put_var_u32(out, meta.icc);
    if let Some(stops) = &meta.cmyk_stops {
        put_stops(stops, out, "metadata CMYK shading stop")?;
    }
    if meta.cmyk_background.is_some() {
        put_optional_f32s(
            meta.cmyk_background.as_ref(),
            out,
            "metadata CMYK shading background",
        )?;
    }
    if meta.cmyk_pixels.is_some() {
        put_optional_bytes(meta.cmyk_pixels.as_deref(), out)?;
    }
    if let Some(source) = &meta.source {
        put_var_u32(out, source.profile);
        put_stops(&source.stops, out, "metadata shading source stop")?;
        put_optional_f32s(
            source.background.as_ref(),
            out,
            "metadata shading source background",
        )?;
        put_optional_bytes(source.pixels.as_deref(), out)?;
    }
    Ok(())
}

fn get_shading_metadata(
    reader: &mut CpReader<'_>,
    bound: usize,
) -> Result<VmShadingMetadata, CheckpointError> {
    let flags = reader.u8()?;
    if flags & !0x0f != 0 {
        return Err(CheckpointError(
            "metadata shading flags are invalid".to_string(),
        ));
    }
    let icc = reader.var_u32()?;
    let cmyk_stops = if flags & 1 != 0 {
        Some(get_stops(reader, bound, "metadata CMYK shading stop")?)
    } else {
        None
    };
    let cmyk_background = if flags & 2 != 0 {
        get_optional_f32s(reader, "metadata CMYK shading background")?
    } else {
        None
    };
    let cmyk_pixels = if flags & 4 != 0 {
        get_optional_bytes(reader)?
    } else {
        None
    };
    let source = if flags & 8 != 0 {
        Some(VmShadingSource {
            profile: reader.var_u32()?,
            stops: get_stops(reader, bound, "metadata shading source stop")?,
            background: get_optional_f32s(reader, "metadata shading source background")?,
            pixels: get_optional_bytes(reader)?,
        })
    } else {
        None
    };
    Ok(VmShadingMetadata {
        icc,
        cmyk_stops,
        cmyk_background,
        cmyk_pixels,
        source,
    })
}

/// Encodes page colour metadata in the shared `PSVC`/`PSPS`/`PSPC` layout.
pub(crate) fn put_page_metadata(
    meta: &VmPageMetadata,
    out: &mut Vec<u8>,
) -> Result<(), CheckpointError> {
    if meta.profiles.len() > u32::MAX as usize {
        return Err(CheckpointError(
            "metadata profile table is too large".to_string(),
        ));
    }
    put_var_len(out, meta.profiles.len())?;
    for profile in &meta.profiles {
        put_profile(profile, out)?;
    }
    put_var_len(out, meta.shadings.len())?;
    for (id, shading) in &meta.shadings {
        put_var_u32(out, *id);
        put_shading_metadata(shading, out)?;
    }
    put_var_len(out, meta.images.len())?;
    for (id, image) in &meta.images {
        put_var_u32(out, *id);
        put_var_u32(out, image.icc);
    }
    Ok(())
}

/// Decodes page colour metadata written by [`put_page_metadata`].
pub(crate) fn get_page_metadata(
    reader: &mut CpReader<'_>,
    bound: usize,
) -> Result<VmPageMetadata, CheckpointError> {
    let profile_count = reader.var_len()?;
    if profile_count > bound.saturating_sub(reader.pos) / 5 {
        return Err(CheckpointError(
            "metadata profile table is invalid".to_string(),
        ));
    }
    let mut profiles = Vec::with_capacity(profile_count.min(1024));
    for _ in 0..profile_count {
        profiles.push(get_profile(reader, bound)?);
    }
    let shading_count = reader.var_len()?;
    if shading_count > bound.saturating_sub(reader.pos) / 6 {
        return Err(CheckpointError(
            "metadata shading table is invalid".to_string(),
        ));
    }
    let mut shadings = BTreeMap::new();
    for _ in 0..shading_count {
        let id = reader.var_u32()?;
        if shadings.contains_key(&id) {
            return Err(CheckpointError(
                "metadata shading id is duplicated".to_string(),
            ));
        }
        let meta = get_shading_metadata(reader, bound)?;
        if meta.icc > profiles.len() as u32 {
            return Err(CheckpointError(
                "metadata shading profile id is invalid".to_string(),
            ));
        }
        if meta
            .source
            .as_ref()
            .is_some_and(|source| source.profile > profiles.len() as u32)
        {
            return Err(CheckpointError(
                "metadata shading source profile id is invalid".to_string(),
            ));
        }
        shadings.insert(id, meta);
    }
    let image_count = reader.var_len()?;
    if image_count > bound.saturating_sub(reader.pos) / 2 {
        return Err(CheckpointError(
            "metadata image table is invalid".to_string(),
        ));
    }
    let mut images = BTreeMap::new();
    for _ in 0..image_count {
        let id = reader.var_u32()?;
        if images.contains_key(&id) {
            return Err(CheckpointError(
                "metadata image id is duplicated".to_string(),
            ));
        }
        let icc = reader.var_u32()?;
        if icc > profiles.len() as u32 {
            return Err(CheckpointError(
                "metadata image profile id is invalid".to_string(),
            ));
        }
        images.insert(id, VmImageMetadata { icc });
    }
    Ok(VmPageMetadata {
        profiles,
        shadings,
        images,
    })
}
