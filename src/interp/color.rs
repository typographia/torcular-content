//! Colour spaces, functions, shadings, mesh rasterisation and image data assembly.

use super::*;

/// `/ColorSpace << /DefaultGray .. /DefaultRGB .. /DefaultCMYK .. >>`:
/// the spaces a resource scope substitutes for the device spaces named in
/// that scope (ISO 32000-1 8.6.5.6).
#[derive(Clone, Debug, Default)]
pub(crate) struct DefaultColorSpaces {
    pub(crate) gray: Option<PdfColorSpace>,
    pub(crate) rgb: Option<PdfColorSpace>,
    pub(crate) cmyk: Option<PdfColorSpace>,
}

impl DefaultColorSpaces {
    /// The ICC profile behind a default space, when it has one.  A CalRGB or
    /// Lab default is not an /ICCBased profile and is left to the caller.
    pub(crate) fn profiled(&self, space: Option<&PdfColorSpace>) -> Option<Arc<IccProfile>> {
        match space? {
            PdfColorSpace::Gray { icc }
            | PdfColorSpace::Rgb { icc }
            | PdfColorSpace::Cmyk { icc } => icc.clone(),
            _ => None,
        }
    }

    pub(crate) fn gray_profile(&self) -> Option<Arc<IccProfile>> {
        self.profiled(self.gray.as_ref())
    }

    pub(crate) fn rgb_profile(&self) -> Option<Arc<IccProfile>> {
        self.profiled(self.rgb.as_ref())
    }

    pub(crate) fn cmyk_profile(&self) -> Option<Arc<IccProfile>> {
        self.profiled(self.cmyk.as_ref())
    }

    /// Uses an output intent as the device CMYK/Gray definition when the
    /// scope names no explicit default of that kind.
    pub(crate) fn seed_output(&mut self, profile: &Arc<IccProfile>) {
        match profile.as_ref() {
            IccProfile::Cmyk(_) => {
                if self.cmyk.is_none() {
                    self.cmyk = Some(PdfColorSpace::Cmyk {
                        icc: Some(Arc::clone(profile)),
                    });
                }
            }
            IccProfile::Gray(_) => {
                if self.gray.is_none() {
                    self.gray = Some(PdfColorSpace::Gray {
                        icc: Some(Arc::clone(profile)),
                    });
                }
            }
            _ => {}
        }
    }

    pub(crate) fn gray(&self) -> PdfColorSpace {
        self.gray
            .clone()
            .unwrap_or(PdfColorSpace::Gray { icc: None })
    }

    pub(crate) fn rgb(&self) -> PdfColorSpace {
        self.rgb.clone().unwrap_or(PdfColorSpace::Rgb { icc: None })
    }

    pub(crate) fn cmyk(&self) -> PdfColorSpace {
        self.cmyk
            .clone()
            .unwrap_or(PdfColorSpace::Cmyk { icc: None })
    }

    /// The default space itself, distinguishing "this scope names none" from
    /// "this scope names the device space".  The scoped lookup walks the
    /// resource stack and needs the distinction; `gray`/`rgb`/`cmyk` above are
    /// the single-scope form with the device fallback.
    pub(crate) fn space(&self, kind: DefaultSpaceKind) -> Option<&PdfColorSpace> {
        match kind {
            DefaultSpaceKind::Gray => self.gray.as_ref(),
            DefaultSpaceKind::Rgb => self.rgb.as_ref(),
            DefaultSpaceKind::Cmyk => self.cmyk.as_ref(),
        }
    }

    /// The ICC profile of one device-space substitution, if it has one.
    pub(crate) fn profile(&self, kind: DefaultSpaceKind) -> Option<Arc<IccProfile>> {
        self.profiled(self.space(kind))
    }
}

/// Which device-space name a default substitution applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DefaultSpaceKind {
    Gray,
    Rgb,
    Cmyk,
}

impl DefaultSpaceKind {
    pub(crate) fn device(self) -> PdfColorSpace {
        match self {
            Self::Gray => PdfColorSpace::Gray { icc: None },
            Self::Rgb => PdfColorSpace::Rgb { icc: None },
            Self::Cmyk => PdfColorSpace::Cmyk { icc: None },
        }
    }
}

/// Resolves inline-image `/ColorSpace` values while a content stream is
/// decoded.
///
/// The vendored reader sizes an inline image's data before the interpreter
/// sees its `BI` operation, so the component count must be known at decode
/// time; the reader itself only understands device names and `/Indexed`.  The
/// resolver supplies the count from the current resource stack and keeps the
/// resolved space, in `BI` order, for the `BI` handler to apply to the
/// decoded image.
///
/// Arrays are parsed against a scratch document: an inline image dictionary
/// holds direct objects only (ISO 32000-1 8.9.7), so there is no indirect
/// reference to follow.
pub(crate) struct InlineColorSpaceResolver {
    pub(crate) resource_scopes: Vec<Arc<ResourceMaps>>,
    pub(crate) defaults: DefaultColorSpaces,
    pub(crate) spaces: std::cell::RefCell<Vec<Option<PdfColorSpace>>>,
}

impl InlineColorSpaceResolver {
    /// One call per `BI`.  `Object::Null` stands for an absent `/CS` (or an
    /// image mask, whose `/CS` the reader ignores).
    pub(crate) fn resolve(&self, object: &Object) -> Option<usize> {
        let (space, device_components) = match object {
            Object::Null => (None, None),
            Object::Name(name) => match inline_device_components(name) {
                // A device name is sized by the reader itself and keeps the
                // scope's `/Default*` substitution, so it records no space.
                Some(components) => (None, Some(components)),
                None => (
                    self.resource_scopes
                        .iter()
                        .rev()
                        .find_map(|scope| scope.color_spaces.get(name.as_slice()).cloned()),
                    None,
                ),
            },
            object => {
                let scratch = Document::new();
                (
                    parse_color_space_with_defaults(&scratch, object, &self.defaults),
                    None,
                )
            }
        };
        let components =
            device_components.or_else(|| space.as_ref().map(PdfColorSpace::components));
        self.spaces.borrow_mut().push(space);
        components
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ResourceMaps {
    pub(crate) fonts: BTreeMap<Vec<u8>, Arc<Font>>,
    pub(crate) color_spaces: BTreeMap<Vec<u8>, PdfColorSpace>,
    /// Device-space substitutions from this scope's `/ColorSpace` dictionary.
    pub(crate) default_color_spaces: DefaultColorSpaces,
    pub(crate) images: FxHashMap<Vec<u8>, Arc<ImageData>>,
    /// Every XObject entry of this scope with its classification (true =
    /// image), collected even in text-only mode where the image data itself
    /// is skipped.  Do uses the innermost scope that names the object: a
    /// form's badge /ImN Do whose image lives only in the form's own
    /// resources must not fall through to an unrelated outer form of the same
    /// name, while a page-level form name must not be mistaken for an image
    /// because some nested scope holds one.
    pub(crate) xobject_names: Arc<FxHashMap<Vec<u8>, bool>>,
    pub(crate) extgstates: Arc<ExtGStateMap>,
    pub(crate) shadings: BTreeMap<Vec<u8>, Arc<ShadingData>>,
    pub(crate) patterns: BTreeMap<Vec<u8>, Arc<PatternData>>,
    pub(crate) shading_patterns: BTreeMap<Vec<u8>, Arc<ShadingPatternData>>,
    pub(crate) properties: BTreeMap<Vec<u8>, torcular_syntax::Dictionary>,
    pub(crate) forms: BTreeMap<Vec<u8>, Arc<FormData>>,
    /// Parse-time conversion limits met while collecting this scope's images
    /// (for example a multi-component `/DeviceN` whose samples are DCT-coded).
    /// The interpreter reports them once per scope as diagnostics.
    pub(crate) notes: Vec<String>,
}

/// Parsed form-resource interning keyed by a structural fingerprint of the
/// `/Resources` dictionary.
///
/// TeX/PGF figures can repeat one large resource dictionary on every glyph
/// Form XObject (the DocLayNet `case_10` page has 2,296 forms sharing a
/// 2,296-entry `/ExtGState` map).  Building one `ResourceMaps` per form made
/// memory and CPU scale with forms × resources; sharing the parsed map keeps
/// both linear in the number of *distinct* dictionaries.  Fingerprint hits
/// are confirmed with `Dictionary`'s full equality, so collisions cannot
/// merge different resources.
#[derive(Default)]
pub(crate) struct ResourceCache {
    pub(crate) entries: HashMap<u64, Vec<(Dictionary, Arc<ResourceMaps>)>>,
    pub(crate) stored: usize,
}

/// Cap the intern table so a document with many *distinct* large resource
/// dictionaries cannot make the cache itself the memory problem.  A miss
/// after the cap still builds a correct (unshared) map.
pub(crate) const RESOURCE_CACHE_LIMIT: usize = 64;

impl ResourceCache {
    pub(crate) fn get(&self, resource: &Dictionary) -> Option<Arc<ResourceMaps>> {
        let fingerprint = resource_fingerprint(resource);
        self.entries
            .get(&fingerprint)?
            .iter()
            .find_map(|(known, maps)| (known == resource).then(|| Arc::clone(maps)))
    }

    pub(crate) fn intern(
        &mut self,
        resource: &Dictionary,
        maps: ResourceMaps,
    ) -> Arc<ResourceMaps> {
        let fingerprint = resource_fingerprint(resource);
        let maps = Arc::new(maps);
        if self.stored >= RESOURCE_CACHE_LIMIT {
            return maps;
        }
        self.entries
            .entry(fingerprint)
            .or_default()
            .push((resource.clone(), Arc::clone(&maps)));
        self.stored += 1;
        maps
    }
}

/// Rough size of a resource dictionary including its one-level children.
/// The top-level `/Resources` usually has only four keys, while the
/// `/ExtGState` child that makes interning worthwhile can have thousands.
pub(crate) fn resource_weight(doc: &Document, resource: &Dictionary) -> usize {
    let mut weight = resource.len();
    for (_, value) in resource {
        if let Ok((_, object)) = doc.dereference(value) {
            match object {
                Object::Dictionary(dict) => weight = weight.saturating_add(dict.len()),
                Object::Stream(stream) => weight = weight.saturating_add(stream.dict.len()),
                _ => {}
            }
        }
    }
    weight
}

pub(crate) fn resource_fingerprint(resource: &Dictionary) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hash_dictionary(resource, &mut hasher, 0);
    hasher.finish()
}

pub(crate) fn hash_dictionary<H: std::hash::Hasher>(dict: &Dictionary, hasher: &mut H, depth: u8) {
    use std::hash::Hash;
    dict.len().hash(hasher);
    for (key, value) in dict {
        key.hash(hasher);
        hash_object(value, hasher, depth);
    }
}

pub(crate) fn hash_object<H: std::hash::Hasher>(object: &Object, hasher: &mut H, depth: u8) {
    use std::hash::Hash;
    if depth >= 8 {
        0xFFu8.hash(hasher);
        return;
    }
    match object {
        Object::Null => 0u8.hash(hasher),
        Object::Boolean(value) => {
            1u8.hash(hasher);
            value.hash(hasher);
        }
        Object::Integer(value) => {
            2u8.hash(hasher);
            value.hash(hasher);
        }
        Object::Real(value) => {
            3u8.hash(hasher);
            value.to_bits().hash(hasher);
        }
        Object::Name(name) => {
            4u8.hash(hasher);
            name.as_slice().hash(hasher);
        }
        Object::String(name, _) => {
            4u8.hash(hasher);
            name.as_slice().hash(hasher);
        }
        Object::Array(values) => {
            5u8.hash(hasher);
            values.len().hash(hasher);
            for value in values {
                hash_object(value, hasher, depth + 1);
            }
        }
        Object::Dictionary(dict) => {
            6u8.hash(hasher);
            hash_dictionary(dict, hasher, depth + 1);
        }
        Object::Stream(stream) => {
            7u8.hash(hasher);
            hash_dictionary(&stream.dict, hasher, depth + 1);
            stream.content.len().hash(hasher);
        }
        Object::Reference((id, generation)) => {
            8u8.hash(hasher);
            id.hash(hasher);
            generation.hash(hasher);
        }
    }
}

/// Page-level image-name collection for the interpreter's `image_names`
/// scope: walks every resource dictionary of the page (the same walk the
/// other collectors use).
impl Interpreter {
    /// Whether the innermost resource scope that names this XObject says it
    /// is an image.  Scopes are consulted innermost first, so an inner form's
    /// image name never resolves through an outer form of the same name and a
    /// page-level form name is never mistaken for a nested image.
    /// The resource dictionary of the content stream being interpreted.
    pub(crate) fn res_arc(&self) -> &Arc<ResourceMaps> {
        self.resource_scopes
            .last()
            .expect("the page scope is always present")
    }

    pub(crate) fn res(&self) -> &ResourceMaps {
        self.res_arc()
    }

    pub(crate) fn image_name_is_image(&self, name: &[u8]) -> bool {
        // Only the current stream's dictionary: a `/Name Do` resolves against
        // those resources and is not inherited, so an outer scope's
        // classification must not decide what an inner stream names (falls
        // back to the forms map, which is what the badge case needs).
        self.res().xobject_names.get(name).copied().unwrap_or(false)
    }

    pub(crate) fn extgstate_lookup(&self, name: &[u8]) -> Option<ExtGState> {
        self.res().extgstates.get(name).cloned()
    }

    /// A named colour space resolved from the innermost scope outwards.
    ///
    /// ISO 32000-1 7.8.3 makes a form's own dictionary the complete list of
    /// names it may use, but pdfium (and this interpreter's comment on
    /// `resource_scopes`) also falls back to the page dictionary for a
    /// missing resource *type*, so a form that ships only an `/XObject` map
    /// still finds the page's `/ColorSpace` entries.  Walking the whole stack
    /// generalises that fallback to nested forms without merging dictionaries.
    pub(crate) fn scoped_color_space(&self, name: &[u8]) -> Option<PdfColorSpace> {
        self.resource_scopes
            .iter()
            .rev()
            .find_map(|scope| scope.color_spaces.get(name).cloned())
    }

    /// Applies an inline image's resolved `/ColorSpace` to its decoded data.
    ///
    /// The reader sized the samples from the resolver's component count, so
    /// only the colour metadata (and, for Indexed/Separation/DeviceN, the
    /// palette) is replaced here.  A space without its own profile keeps the
    /// default substitution the decoder already applied to a device name
    /// (ISO 32000-1 8.6.5.6).
    pub(crate) fn apply_inline_color_space(
        &mut self,
        image: &mut ImageData,
        space: &PdfColorSpace,
    ) {
        let to_rgb = |rgba: [f32; 4]| {
            [
                (rgba[0] * 255.0).round().clamp(0.0, 255.0) as u8,
                (rgba[1] * 255.0).round().clamp(0.0, 255.0) as u8,
                (rgba[2] * 255.0).round().clamp(0.0, 255.0) as u8,
            ]
        };
        match space {
            PdfColorSpace::Gray { icc } => {
                image.color_space = ImageColorSpace::Gray;
                image.lab = false;
                if let Some(icc) = icc {
                    image.icc = Some(Arc::clone(icc));
                }
            }
            PdfColorSpace::Rgb { icc } => {
                image.color_space = ImageColorSpace::Rgb;
                image.lab = false;
                if let Some(icc) = icc {
                    image.icc = Some(Arc::clone(icc));
                }
            }
            PdfColorSpace::Cmyk { icc } => {
                image.color_space = ImageColorSpace::Cmyk;
                image.lab = false;
                if let Some(icc) = icc {
                    image.icc = Some(Arc::clone(icc));
                }
            }
            PdfColorSpace::CalRgb { transform } => {
                image.color_space = ImageColorSpace::Rgb;
                image.lab = false;
                image.icc = Some(Arc::new(IccProfile::CalRgb((**transform).clone())));
            }
            PdfColorSpace::Lab => {
                // Raw Lab samples are not RGB: the flag makes the renderer
                // apply the Table 89 ranges and the CIE conversion.
                image.color_space = ImageColorSpace::Rgb;
                image.lab = true;
                image.icc = None;
            }
            PdfColorSpace::Indexed { base, palette } => {
                let colors = palette
                    .iter()
                    .map(|entry| to_rgb(base.to_rgba(entry)))
                    .collect::<Vec<_>>();
                let cmyk = matches!(base.as_ref(), PdfColorSpace::Cmyk { .. }).then(|| {
                    palette
                        .iter()
                        .map(|entry| {
                            let mut tint = [0u8; 4];
                            for (channel, slot) in tint.iter_mut().enumerate() {
                                *slot = (entry.get(channel).copied().unwrap_or(0.0) * 255.0)
                                    .round()
                                    .clamp(0.0, 255.0)
                                    as u8;
                            }
                            tint
                        })
                        .collect::<Vec<_>>()
                });
                image.color_space = ImageColorSpace::Indexed;
                image.palette = Some(Arc::new(colors));
                // The palette above is the parse-time (intent 0 / BPC off)
                // conversion; keep an ICC RGB alternate's source components
                // so the renderer can re-convert it for the page's intent.
                let policy_profile = base.policy_profile();
                let keep = policy_profile
                    .as_ref()
                    .is_some_and(|profile| !matches!(profile.as_ref(), IccProfile::Cmyk(_)));
                image.palette_icc = if keep { policy_profile } else { None };
                image.palette_src = if keep {
                    palette
                        .iter()
                        .map(|entry| {
                            base.profile_components(entry).map(|source| {
                                let mut out = [0u8; 4];
                                for (slot, value) in out.iter_mut().zip(source.iter()) {
                                    *slot = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                                }
                                out
                            })
                        })
                        .collect::<Option<Vec<[u8; 4]>>>()
                        .map(Arc::new)
                } else {
                    None
                };
                image.cmyk_palette_icc = match base.as_ref() {
                    PdfColorSpace::Cmyk { icc } => icc.clone(),
                    _ => None,
                };
                image.cmyk_palette = cmyk.map(Arc::new);
                image.icc = None;
                image.lab = false;
            }
            PdfColorSpace::Separation { .. } | PdfColorSpace::DeviceN { .. }
                if space.components() > 1 =>
            {
                // N>1 DeviceN: one tint per source component, so a single
                // 256-entry ramp cannot represent the image.  Convert every
                // sample through the tint transform now (pdf.js does the same
                // in PDFImage.createImageData for a non-device space).
                if let Err(note) = convert_device_n_image(image, space) {
                    self.diagnostics.push(format!("inline image: {note}"));
                }
            }
            PdfColorSpace::Separation { .. } | PdfColorSpace::DeviceN { .. } => {
                // The same 256-entry ramp the XObject path builds; an ICC RGB
                // alternate also keeps the transformed device components so
                // the renderer re-converts under the page intent.
                let policy_profile = space.policy_profile();
                let mut source_ok = policy_profile.is_some();
                let mut colors = Vec::with_capacity(256);
                let mut source_entries = Vec::with_capacity(256);
                for index in 0..=255u16 {
                    let tint = f32::from(index as u8) / 255.0;
                    colors.push(to_rgb(space.to_rgba(&[tint])));
                    if source_ok {
                        match space.profile_components(&[tint]) {
                            Some(source) => {
                                let mut entry = [0u8; 4];
                                for (slot, value) in entry.iter_mut().zip(source.iter()) {
                                    *slot = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                                }
                                source_entries.push(entry);
                            }
                            None => source_ok = false,
                        }
                    }
                }
                image.color_space = ImageColorSpace::Indexed;
                image.palette = Some(Arc::new(colors));
                image.palette_icc = None;
                image.palette_src = None;
                if let Some(profile) = policy_profile {
                    if matches!(profile.as_ref(), IccProfile::Cmyk(_)) {
                        // A CMYK alternate feeds the ink passes: each tint's
                        // transformed device components are already 0..1, so
                        // they become the indexed ink palette and keep the
                        // profile for the PCS link into the group.  The baked
                        // RGB ramp above remains the no-ink fallback.
                        if source_ok {
                            image.cmyk_palette = Some(Arc::new(source_entries));
                            image.cmyk_palette_icc = Some(profile);
                        }
                    } else {
                        image.palette_icc = Some(profile);
                        if source_ok {
                            image.palette_src = Some(Arc::new(source_entries));
                        }
                    }
                }
                image.icc = None;
                image.lab = false;
            }
        }
    }

    /// The substitution for a device-space name, innermost scope first.
    pub(crate) fn scoped_default(&self, kind: DefaultSpaceKind) -> PdfColorSpace {
        if let Some(space) = self
            .resource_scopes
            .iter()
            .rev()
            .find_map(|scope| scope.default_color_spaces.space(kind).cloned())
        {
            return space;
        }
        if let Some(profile) = self.output_intent.as_ref() {
            match (kind, profile.as_ref()) {
                (DefaultSpaceKind::Cmyk, IccProfile::Cmyk(_)) => {
                    return PdfColorSpace::Cmyk {
                        icc: Some(Arc::clone(profile)),
                    };
                }
                (DefaultSpaceKind::Gray, IccProfile::Gray(_)) => {
                    return PdfColorSpace::Gray {
                        icc: Some(Arc::clone(profile)),
                    };
                }
                _ => {}
            }
        }
        kind.device()
    }

    /// The stack's effective `/Default*` substitutions, merged by category.
    /// An image parsed while the resource maps were built only knows its own
    /// scope's defaults; this lets the paint path fill in a default the
    /// enclosing page or form names (ISO 32000-1 8.6.5.6).
    pub(crate) fn scoped_default_color_spaces(&self) -> DefaultColorSpaces {
        let mut merged = DefaultColorSpaces::default();
        for scope in self.resource_scopes.iter().rev() {
            for (slot, kind) in [
                (&mut merged.gray, DefaultSpaceKind::Gray),
                (&mut merged.rgb, DefaultSpaceKind::Rgb),
                (&mut merged.cmyk, DefaultSpaceKind::Cmyk),
            ] {
                if slot.is_none() {
                    *slot = scope.default_color_spaces.space(kind).cloned();
                }
            }
        }
        if let Some(profile) = self.output_intent.as_ref() {
            merged.seed_output(profile);
        }
        merged
    }

    /// An image with the stack's device-space substitutions applied when the
    /// image was parsed in a scope that named none.  Only the colour metadata
    /// is patched (the samples are untouched), and the profile Arc is shared
    /// with the scope so repeated `Do`s keep one cache entry.
    pub(crate) fn scoped_image(&self, image: &Arc<ImageData>) -> Arc<ImageData> {
        if image.image_mask {
            return Arc::clone(image);
        }
        let kind = match image.color_space {
            ImageColorSpace::Gray => DefaultSpaceKind::Gray,
            ImageColorSpace::Rgb => DefaultSpaceKind::Rgb,
            ImageColorSpace::Cmyk => DefaultSpaceKind::Cmyk,
            ImageColorSpace::Indexed => {
                // An Indexed palette with a CMYK base: the RGB palette was
                // converted with the scope's default base space, but a group
                // link needs the profile behind it.
                let profile = self.scoped_default(DefaultSpaceKind::Cmyk);
                if image.cmyk_palette_icc.is_some() || image.cmyk_palette.is_none() {
                    return Arc::clone(image);
                }
                let Some(profile) = default_profile(&profile) else {
                    return Arc::clone(image);
                };
                let mut patched = (**image).clone();
                patched.cmyk_palette_icc = Some(profile);
                return Arc::new(patched);
            }
        };
        if image.icc.is_some() {
            return Arc::clone(image);
        }
        let Some(profile) = default_profile(&self.scoped_default(kind)) else {
            return Arc::clone(image);
        };
        let mut patched = (**image).clone();
        patched.icc = Some(profile);
        Arc::new(patched)
    }
}

/// The ICC profile a parsed default space carries, without allocating.
pub(crate) fn default_profile(space: &PdfColorSpace) -> Option<Arc<IccProfile>> {
    match space {
        PdfColorSpace::Gray { icc } | PdfColorSpace::Rgb { icc } | PdfColorSpace::Cmyk { icc } => {
            icc.clone()
        }
        _ => None,
    }
}

pub(crate) fn extend_shadings(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    shadings: &mut BTreeMap<Vec<u8>, Arc<ShadingData>>,
) {
    let Ok(entries) = resource
        .get_deref(b"Shading", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        let object = match value {
            Object::Reference(id) => doc.get_object(*id).ok(),
            object => Some(object),
        };
        let Some(object) = object else {
            continue;
        };
        let (dict, stream) = match object {
            Object::Dictionary(dict) => (dict, None),
            Object::Stream(stream) => (&stream.dict, Some(stream)),
            _ => continue,
        };
        if let Some(shading) = parse_shading(doc, dict, stream) {
            shadings.insert(name.to_vec(), Arc::new(shading));
        }
    }
}

pub(crate) enum Type4BatchOutcome {
    Values(Vec<f32>),
    Unavailable,
    Interrupted,
}

const TYPE4_SHADING_STEP_BUDGET: u64 = 100_000_000;
const TYPE4_BATCH_CHUNK_SAMPLES: usize = 256;

#[derive(Clone, Debug)]
pub(crate) enum ShadingFunction {
    Exponential {
        c0: Vec<f32>,
        c1: Vec<f32>,
        n: f32,
    },
    /// FunctionType 0: a lattice of pre-decoded samples.  `samples[k]` holds
    /// the k-th lattice point's output components (already mapped through
    /// /Decode and clamped to /Range); evaluation normalises the input
    /// through /Domain and interpolates linearly between the bracketing
    /// lattice points (pdfium CPDF_SampledFunction; /Order 3 spline
    /// interpolation stays linear, matching pdfium's linear fallback for
    /// shading use).
    Sampled {
        samples: Arc<Vec<Vec<f32>>>,
        domain: [f32; 2],
    },
    Stitching {
        functions: Vec<ShadingFunction>,
        bounds: Vec<f32>,
        encode: Vec<f32>,
    },
    Type4 {
        program: Vec<PsToken>,
        inputs: usize,
        outputs: usize,
        /// Original PostScript stream, retained for an optional wasm-JIT
        /// batch executor.  `program` remains the interpreter ground truth.
        source: String,
        /// One compiled VM procedure shared by every sample of this function.
        compiled_vm: Arc<std::sync::OnceLock<Arc<crate::ps_ir::PsProgram>>>,
    },
}

impl ShadingFunction {
    pub(crate) fn eval(&self, t: f32) -> Vec<f32> {
        self.eval_inputs(&[t])
    }

    pub(crate) fn eval_inputs(&self, inputs: &[f32]) -> Vec<f32> {
        match self {
            Self::Exponential { c0, c1, n } => {
                let t = inputs.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let factor = t.powf(*n);
                c0.iter()
                    .zip(c1.iter())
                    .map(|(start, end)| start + (end - start) * factor)
                    .collect()
            }
            Self::Sampled { samples, domain } => {
                let samples = samples.as_slice();
                if samples.is_empty() {
                    return Vec::new();
                }
                if samples.len() == 1 {
                    return samples[0].clone();
                }
                // Normalise through /Domain, then interpolate along the
                // single input axis between the bracketing lattice points
                // (ISO 32000-1 7.10.4).
                let span = domain[1] - domain[0];
                let t = if span > 0.0 {
                    (inputs
                        .first()
                        .copied()
                        .unwrap_or(domain[0])
                        .clamp(domain[0], domain[1])
                        - domain[0])
                        / span
                } else {
                    0.0
                };
                let scaled = t * (samples.len() - 1) as f32;
                let index = (scaled as usize).min(samples.len() - 2);
                let frac = scaled - index as f32;
                let (start, end) = (&samples[index], &samples[index + 1]);
                start
                    .iter()
                    .zip(end.iter())
                    .map(|(a, b)| a + (b - a) * frac)
                    .collect()
            }
            Self::Stitching {
                functions,
                bounds,
                encode,
            } => {
                let t = inputs.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let mut index = 0;
                while index < bounds.len() && t > bounds[index] {
                    index += 1;
                }
                let start = if index == 0 { 0.0 } else { bounds[index - 1] };
                let end = bounds.get(index).copied().unwrap_or(1.0);
                let span = (end - start).max(f32::EPSILON);
                let encoded = encode.get(index * 2).copied().unwrap_or(0.0)
                    + (t - start) / span
                        * (encode.get(index * 2 + 1).copied().unwrap_or(1.0)
                            - encode.get(index * 2).copied().unwrap_or(0.0));
                functions
                    .get(index)
                    .map(|function| function.eval(encoded))
                    .unwrap_or_default()
            }
            Self::Type4 {
                program,
                outputs,
                compiled_vm,
                ..
            } => {
                #[cfg(feature = "interp")]
                if crate::postscript_mode() == crate::PostScriptMode::Interp {
                    return eval_type4_legacy(program, inputs, *outputs);
                }
                let compiled =
                    compiled_vm.get_or_init(|| crate::ps_vm::compile_program_optimized(program));
                crate::ps_vm::eval_type4_vm_compiled(compiled, inputs, *outputs)
            }
        }
    }

    /// Input arity when this function can be evaluated as one direct Type 4
    /// batch; `None` for exponential/sampled/stitching functions.
    pub(crate) fn batch_inputs(&self) -> Option<usize> {
        match self {
            Self::Type4 { inputs, .. } => Some(*inputs),
            _ => None,
        }
    }

    /// Output arity when this function can be evaluated as one direct Type 4
    /// batch; `None` for exponential/sampled/stitching functions.
    pub(crate) fn batch_outputs(&self) -> Option<usize> {
        match self {
            Self::Type4 { outputs, .. } => Some(*outputs),
            _ => None,
        }
    }

    /// Try the optional host batch executor for a whole Type 4 sample grid.
    /// Returns `None` when no executor is installed, the input stride does
    /// not match `/Domain`, or the host rejected the program; callers then
    /// use the interpreter path unchanged.
    pub(crate) fn eval_inputs_batch(&self, input_data: &[f32]) -> Type4BatchOutcome {
        let Self::Type4 {
            source,
            inputs,
            outputs,
            program,
            compiled_vm,
            ..
        } = self
        else {
            return Type4BatchOutcome::Unavailable;
        };
        if *inputs == 0 || input_data.len() % *inputs != 0 {
            return Type4BatchOutcome::Unavailable;
        }
        let count = input_data.len() / *inputs;
        if let Some(executor) = crate::type4_batch_executor() {
            // Chunk the host grid so a wall-clock deadline can stop between
            // chunks; each chunk still uses the cached JIT/wasm program.
            let mut values = Vec::with_capacity(count * *outputs);
            let stride = *inputs * TYPE4_BATCH_CHUNK_SAMPLES;
            for chunk in input_data.chunks(stride) {
                if crate::type4_budget_exhausted() {
                    return Type4BatchOutcome::Interrupted;
                }
                let chunk_count = chunk.len() / *inputs;
                match executor(source, *inputs, *outputs, chunk) {
                    Some(chunk_values) if chunk_values.len() == chunk_count * *outputs => {
                        values.extend_from_slice(&chunk_values);
                    }
                    _ => return Type4BatchOutcome::Unavailable,
                }
            }
            if crate::type4_budget_exhausted() {
                return Type4BatchOutcome::Interrupted;
            }
            return if values.len() == count * *outputs {
                Type4BatchOutcome::Values(values)
            } else {
                Type4BatchOutcome::Unavailable
            };
        }
        #[cfg(feature = "interp")]
        if crate::postscript_mode() == crate::PostScriptMode::Interp {
            return Type4BatchOutcome::Unavailable;
        }
        let compiled = compiled_vm.get_or_init(|| crate::ps_vm::compile_program_optimized(program));
        match crate::ps_vm::eval_type4_vm_batch(compiled, input_data, *inputs, *outputs) {
            Some(values) if values.len() == count * *outputs => Type4BatchOutcome::Values(values),
            Some(_) => Type4BatchOutcome::Unavailable,
            None if crate::type4_budget_exhausted() => Type4BatchOutcome::Interrupted,
            None => Type4BatchOutcome::Unavailable,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PdfColorSpace {
    /// `/DeviceGray`, or an `/ICCBased` one-channel profile with a kTRC.
    Gray {
        icc: Option<Arc<IccProfile>>,
    },
    /// `/DeviceRGB`, or an `/ICCBased` three-channel profile that converts
    /// the components to sRGB.
    Rgb {
        icc: Option<Arc<IccProfile>>,
    },
    /// `/DeviceCMYK`, or an `/ICCBased` four-channel profile that converts
    /// the tints to sRGB.
    Cmyk {
        icc: Option<Arc<IccProfile>>,
    },
    Lab,
    /// CalRGB: the parametric CIE pipeline (Bradford to the D50 PCS), not
    /// plain sRGB components.
    CalRgb {
        transform: Arc<torcular_display::icc::ParametricRgb>,
    },
    Indexed {
        base: Box<PdfColorSpace>,
        palette: Arc<Vec<Vec<f32>>>,
    },
    Separation {
        alternate: Box<PdfColorSpace>,
        tint: Option<ShadingFunction>,
    },
    DeviceN {
        count: usize,
        alternate: Box<PdfColorSpace>,
        tint: Option<ShadingFunction>,
    },
}

/// Quantises a 0..1 component to the 8-bit domain the ICC transforms take.
pub(crate) fn to_byte(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

impl PdfColorSpace {
    /// Default /Decode range for one component of this space (ISO 32000-1
    /// Table 89).  Everything is 0..1 except Lab.
    pub(crate) fn decode_range(&self, index: usize) -> (f32, f32) {
        match self {
            Self::Lab => {
                if index == 0 {
                    (0.0, 100.0)
                } else {
                    (-128.0, 127.0)
                }
            }
            _ => (0.0, 1.0),
        }
    }

    /// The ICC profile carried by this space, for spaces that have one.
    pub(crate) fn profile(&self) -> Option<Arc<IccProfile>> {
        match self {
            Self::Gray { icc } | Self::Rgb { icc } | Self::Cmyk { icc } => icc.clone(),
            _ => None,
        }
    }

    /// The ICC profile that makes this space's RGB conversion depend on the
    /// rendering intent or BPC.  A CMYK profile always does (per-intent
    /// tables plus a detected black point), as does an RGB LUT; a matrix/TRC
    /// RGB shaper and a Gray kTRC do not.  Indexed, Separation and DeviceN
    /// delegate through their alternate space.
    pub(crate) fn policy_profile(&self) -> Option<Arc<IccProfile>> {
        match self {
            Self::Cmyk { icc: Some(profile) } => {
                matches!(profile.as_ref(), IccProfile::Cmyk(_)).then(|| Arc::clone(profile))
            }
            Self::Rgb { icc: Some(profile) } => {
                matches!(profile.as_ref(), IccProfile::Rgb(_)).then(|| Arc::clone(profile))
            }
            Self::Indexed { base, .. } => base.policy_profile(),
            Self::Separation { alternate, .. } | Self::DeviceN { alternate, .. } => {
                alternate.policy_profile()
            }
            _ => None,
        }
    }

    /// Device components in the space behind [policy_profile](Self::policy_profile),
    /// padded to four.  `None` when the values do not resolve to such a space.
    pub(crate) fn profile_components(&self, values: &[f32]) -> Option<[f32; 4]> {
        let component = |index: usize| values.get(index).copied().unwrap_or(0.0).clamp(0.0, 1.0);
        match self {
            Self::Gray { .. } => Some([component(0), 0.0, 0.0, 0.0]),
            Self::Rgb { .. } => Some([component(0), component(1), component(2), 0.0]),
            Self::Cmyk { .. } => Some([component(0), component(1), component(2), component(3)]),
            Self::Indexed { base, palette } => {
                let index = values.first().copied().unwrap_or(0.0).max(0.0) as usize;
                palette
                    .get(index)
                    .and_then(|entry| base.profile_components(entry))
            }
            Self::Separation { alternate, tint } => {
                let input = values.first().copied().unwrap_or(0.0);
                let converted = tint
                    .as_ref()
                    .map(|function| function.eval(input))
                    .unwrap_or_else(|| vec![input]);
                alternate.profile_components(&converted)
            }
            Self::DeviceN {
                count,
                alternate,
                tint,
            } => {
                let inputs = values
                    .iter()
                    .copied()
                    .chain(std::iter::repeat_n(0.0, count.saturating_sub(values.len())))
                    .take(*count)
                    .collect::<Vec<_>>();
                let converted = tint
                    .as_ref()
                    .map(|function| function.eval_inputs(&inputs))
                    .unwrap_or(inputs);
                alternate.profile_components(&converted)
            }
            Self::Lab | Self::CalRgb { .. } => None,
        }
    }

    pub(crate) fn components(&self) -> usize {
        match self {
            Self::Gray { .. } => 1,
            Self::Rgb { .. } | Self::Lab | Self::CalRgb { .. } => 3,
            Self::Cmyk { .. } => 4,
            Self::Indexed { .. } | Self::Separation { .. } => 1,
            Self::DeviceN { count, .. } => *count,
        }
    }

    /// Parse-time conversion: intent 0 with BPC explicitly off.  A shading
    /// that depends on the state keeps its source behind
    /// [torcular_display::ShadingSource] and re-converts at paint time.
    pub(crate) fn to_rgba(&self, values: &[f32]) -> [f32; 4] {
        self.to_rgba_with_policy(values, 0, Bpc::Off)
    }

    /// [to_rgba_with_policy](Self::to_rgba_with_policy) under the engine's
    /// default BPC policy.
    pub(crate) fn to_rgba_with_intent(&self, values: &[f32], intent: u8) -> [f32; 4] {
        self.to_rgba_with_policy(values, intent, Bpc::Default)
    }

    /// `intent` is the ICC rendering intent index (0 perceptual, 1 relative
    /// colorimetric, 2 saturation, 3 absolute).  Only ICC LUT spaces carry
    /// per-intent tables; every other space ignores it.  `bpc` is the
    /// black-point policy, which only an ICC LUT conversion uses.
    pub(crate) fn to_rgba_with_policy(&self, values: &[f32], intent: u8, bpc: Bpc) -> [f32; 4] {
        match self {
            Self::CalRgb { transform } => {
                let rgb = transform.apply([
                    values.first().copied().unwrap_or(0.0),
                    values.get(1).copied().unwrap_or(0.0),
                    values.get(2).copied().unwrap_or(0.0),
                ]);
                [rgb[0], rgb[1], rgb[2], 1.0]
            }
            Self::Gray { icc } => {
                let gray = values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                match icc.as_deref() {
                    Some(IccProfile::Gray(profile)) => {
                        let rgb = profile.apply(to_byte(gray));
                        [
                            f32::from(rgb[0]) / 255.0,
                            f32::from(rgb[1]) / 255.0,
                            f32::from(rgb[2]) / 255.0,
                            1.0,
                        ]
                    }
                    _ => [gray, gray, gray, 1.0],
                }
            }
            Self::Rgb { icc } => {
                let red = values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let green = values.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let blue = values.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                match icc.as_deref() {
                    Some(IccProfile::Rgb(profile)) => {
                        let rgb = profile.apply_with_policy(
                            [to_byte(red), to_byte(green), to_byte(blue)],
                            intent,
                            bpc,
                        );
                        [
                            f32::from(rgb[0]) / 255.0,
                            f32::from(rgb[1]) / 255.0,
                            f32::from(rgb[2]) / 255.0,
                            1.0,
                        ]
                    }
                    _ => [red, green, blue, 1.0],
                }
            }
            Self::Cmyk { icc } => {
                let c = values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let m = values.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let y = values.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let k = values.get(3).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let rgb = match icc.as_deref() {
                    Some(IccProfile::Cmyk(profile)) => profile.apply_with_policy(
                        [to_byte(c), to_byte(m), to_byte(y), to_byte(k)],
                        intent,
                        bpc,
                    ),
                    _ => torcular_display::cmyk::to_rgb_f32(c, m, y, k),
                };
                [
                    f32::from(rgb[0]) / 255.0,
                    f32::from(rgb[1]) / 255.0,
                    f32::from(rgb[2]) / 255.0,
                    1.0,
                ]
            }
            Self::Lab => lab_to_rgba(values),
            Self::Indexed { base, palette } => {
                let index = values.first().copied().unwrap_or(0.0).max(0.0) as usize;
                palette
                    .get(index)
                    .map(|entry| base.to_rgba_with_policy(entry, intent, bpc))
                    .unwrap_or([0.0, 0.0, 0.0, 1.0])
            }
            Self::Separation { alternate, tint } => {
                let input = values.first().copied().unwrap_or(0.0);
                let converted = tint
                    .as_ref()
                    .map(|function| function.eval(input))
                    .unwrap_or_else(|| vec![input]);
                alternate.to_rgba_with_policy(&converted, intent, bpc)
            }
            Self::DeviceN {
                count,
                alternate,
                tint,
            } => {
                let inputs = values
                    .iter()
                    .copied()
                    .chain(std::iter::repeat_n(0.0, count.saturating_sub(values.len())))
                    .take(*count)
                    .collect::<Vec<_>>();
                let converted = tint
                    .as_ref()
                    .map(|function| function.eval_inputs(&inputs))
                    .unwrap_or(inputs);
                alternate.to_rgba_with_policy(&converted, intent, bpc)
            }
        }
    }
}

pub(crate) fn lab_to_rgba(values: &[f32]) -> [f32; 4] {
    let rgb = torcular_display::icc::lab_to_srgb(
        values.first().copied().unwrap_or(0.0),
        values.get(1).copied().unwrap_or(0.0),
        values.get(2).copied().unwrap_or(0.0),
    );
    [rgb[0], rgb[1], rgb[2], 1.0]
}

/// The `/Alternate` space of an `/ICCBased` array, unless it is ICCBased
/// itself (ISO 32000-1 Table 67 forbids that).
pub(crate) fn icc_alternate_space(
    doc: &Document,
    array: &[Object],
    defaults: &DefaultColorSpaces,
) -> Option<PdfColorSpace> {
    let (_, space) = doc.dereference(array.get(2)?).ok()?;
    let chained = space
        .as_array()
        .ok()
        .and_then(|array| array.first())
        .and_then(|kind| kind.as_name().ok())
        == Some(b"ICCBased");
    if chained {
        return None;
    }
    parse_color_space_with_defaults(doc, space, defaults)
}

/// Parses a colour-space object without device-space substitutions.
pub(crate) fn parse_color_space(doc: &Document, object: &Object) -> Option<PdfColorSpace> {
    parse_color_space_with_defaults(doc, object, &DefaultColorSpaces::default())
}

/// Parses a colour-space object, resolving the device-space names to the
/// `/DefaultGray//DefaultRGB//DefaultCMYK` substitutions of `defaults`
/// (ISO 32000-1 8.6.5.6).
///
/// The substitutions themselves are already-parsed spaces, so recursion into
/// them cannot cascade: a `/DefaultCMYK` that is itself a DeviceCMYK name was
/// resolved with an empty default set when the dictionary was read.
pub(crate) fn parse_color_space_with_defaults(
    doc: &Document,
    object: &Object,
    defaults: &DefaultColorSpaces,
) -> Option<PdfColorSpace> {
    let (_, object) = doc.dereference(object).ok()?;
    match object {
        Object::Name(name) => match name.as_slice() {
            b"DeviceGray" => Some(defaults.gray()),
            b"DeviceRGB" => Some(defaults.rgb()),
            b"DeviceCMYK" => Some(defaults.cmyk()),
            _ => None,
        },
        Object::Array(array) => {
            let kind = array.first()?.as_name().ok()?;
            match kind {
                b"Indexed" => {
                    let base = parse_color_space_with_defaults(doc, array.get(1)?, defaults)?;
                    let high = doc
                        .dereference(array.get(2)?)
                        .ok()
                        .and_then(|(_, value)| value.as_i64().ok())
                        .unwrap_or(0)
                        .clamp(0, 65535) as usize;
                    let lookup = doc.dereference(array.get(3)?).ok()?;
                    // ISO 32000-1 Table 92: the lookup may be a string or a
                    // stream; pdfium reads both (cpdf_colorspace.cpp
                    // CPDF_IndexedCS::v_Load reads the stream's plain bytes).
                    let lookup: Vec<u8> = match lookup.1 {
                        Object::String(bytes, _) => bytes.to_vec(),
                        Object::Stream(stream) => stream.get_plain_content().ok()?,
                        _ => return None,
                    };
                    let components = base.components();
                    if components == 0 {
                        return None;
                    }
                    let entries = (high + 1).min(lookup.len() / components);
                    let mut palette = Vec::with_capacity(entries);
                    for index in 0..entries {
                        palette.push(
                            lookup[index * components..(index + 1) * components]
                                .iter()
                                .enumerate()
                                .map(|(component, value)| {
                                    // Palette bytes are sample values in the
                                    // base space: 0..1 for every space except
                                    // Lab, whose default ranges are L 0..100
                                    // and a*/b* -128..127 (ISO 32000-1 Table
                                    // 89).
                                    let (low, high) = base.decode_range(component);
                                    low + (high - low) * (f32::from(*value) / 255.0)
                                })
                                .collect(),
                        );
                    }
                    Some(PdfColorSpace::Indexed {
                        base: Box::new(base),
                        palette: Arc::new(palette),
                    })
                }
                b"ICCBased" => {
                    let stream = dereference_stream(doc, array.get(1)?)?;
                    let components = stream.dict.get(b"N").and_then(Object::as_i64).unwrap_or(3);
                    let icc = icc_profile(doc, object);
                    // A reader that cannot use the profile falls back to the
                    // /Alternate space (ISO 32000-1 Table 67), which must not
                    // itself be ICCBased; refusing that chain also keeps the
                    // recursion finite on a malformed file.
                    if icc.is_none() {
                        if let Some(alternate) = icc_alternate_space(doc, array, defaults) {
                            return Some(alternate);
                        }
                    }
                    Some(match components {
                        1 => PdfColorSpace::Gray { icc },
                        4 => PdfColorSpace::Cmyk { icc },
                        _ => PdfColorSpace::Rgb { icc },
                    })
                }
                b"CalRGB" => {
                    // A parametric CIE-based space: pdfium runs it through
                    // its lcms-based colour management (Bradford adaptation
                    // to the D50 PCS), not plain sRGB components.  Spec-
                    // invalid parameters fall back to DeviceRGB.
                    let dict = doc
                        .dereference(array.get(1)?)
                        .ok()
                        .and_then(|(_, object)| object.as_dict().ok());
                    let param = |key: &[u8]| -> Option<Vec<f64>> {
                        let object = dict?.get_deref(key, doc).ok()?;
                        let (_, object) = doc.dereference(object).ok()?;
                        let array = object.as_array().ok()?;
                        Some(
                            array
                                .iter()
                                .filter_map(|value| {
                                    doc.dereference(value)
                                        .ok()
                                        .and_then(|(_, value)| value.as_float().ok())
                                })
                                .map(f64::from)
                                .collect::<Vec<_>>(),
                        )
                    };
                    let white_point = param(b"WhitePoint")
                        .filter(|values| values.len() >= 3)
                        .map(|values| [values[0], values[1], values[2]])
                        .unwrap_or([0.9505, 1.0, 1.089]);
                    let gamma = param(b"Gamma").filter(|values| values.len() >= 3);
                    let matrix = param(b"Matrix").filter(|values| values.len() == 9);
                    let gamma = gamma.unwrap_or_else(|| vec![1.0, 1.0, 1.0]);
                    // /Matrix is three primary triples (X,Y,Z per
                    // component), i.e. column-major: pdfium's GetRGB reads
                    // X = m0*R + m3*G + m6*B (cpdf_colorspace.cpp:796-800).
                    let matrix = matrix.map(|values| {
                        [
                            [values[0], values[3], values[6]],
                            [values[1], values[4], values[7]],
                            [values[2], values[5], values[8]],
                        ]
                    });
                    let transform = torcular_display::icc::ParametricRgb::cal_rgb(
                        white_point,
                        [gamma[0], gamma[1], gamma[2]],
                        matrix,
                    );
                    transform
                        .map(|transform| PdfColorSpace::CalRgb {
                            transform: Arc::new(transform),
                        })
                        .or(Some(PdfColorSpace::Rgb { icc: None }))
                }
                b"CalGray" => {
                    // pdfium's CPDF_CalGray::GetRGB is the identity — the
                    // gray component passes through and the dict's
                    // WhitePoint/Gamma never apply (cpdf_colorspace.cpp).
                    Some(PdfColorSpace::Gray { icc: None })
                }
                b"Lab" => Some(PdfColorSpace::Lab),
                b"Separation" => {
                    let alternate = parse_color_space_with_defaults(doc, array.get(2)?, defaults)?;
                    let tint = array.get(3).and_then(|tint| parse_function(doc, tint));
                    Some(PdfColorSpace::Separation {
                        alternate: Box::new(alternate),
                        tint,
                    })
                }
                b"DeviceN" => {
                    let count = array
                        .get(1)
                        .and_then(|names| doc.dereference(names).ok())
                        .and_then(|(_, names)| names.as_array().ok())
                        .map(Vec::len)
                        .unwrap_or(1);
                    let alternate = parse_color_space_with_defaults(doc, array.get(2)?, defaults)?;
                    let tint = array.get(3).and_then(|tint| parse_function(doc, tint));
                    Some(PdfColorSpace::DeviceN {
                        count,
                        alternate: Box::new(alternate),
                        tint,
                    })
                }
                b"Pattern" => {
                    // A pattern colour space carries the tint components in
                    // its base space (ISO 32000-1 8.6.6.3): `[/Pattern
                    // /DeviceRGB]` with `/P0 scn 0 0 1` keeps (0 0 1) as an
                    // RGB colour alongside the pattern selection.  Reuse the
                    // base for component conversion so an uncoloured
                    // pattern's tint matches the colour state; a bare
                    // /Pattern (no base) has no colour components and stays
                    // unregistered.
                    match array.get(1) {
                        Some(base) => parse_color_space_with_defaults(doc, base, defaults),
                        None => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Reads only the `/DefaultGray//DefaultRGB//DefaultCMYK` entries of one
/// resource dictionary.  A `/Group /CS` on a form is interpreted before its
/// resource maps are built and only needs these, and a default that names a
/// device space resolves to the device space itself (empty defaults), so the
/// definitions never cascade.
pub(crate) fn parse_default_color_spaces(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    defaults: &mut DefaultColorSpaces,
) {
    let Ok(entries) = resource
        .get_deref(b"ColorSpace", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    let empty = DefaultColorSpaces::default();
    for (name, value) in entries.iter() {
        let slot = match name.as_slice() {
            b"DefaultGray" => &mut defaults.gray,
            b"DefaultRGB" => &mut defaults.rgb,
            b"DefaultCMYK" => &mut defaults.cmyk,
            _ => continue,
        };
        if slot.is_none() {
            if let Some(space) = parse_color_space_with_defaults(doc, value, &empty) {
                *slot = Some(space);
            }
        }
    }
}

pub(crate) fn extend_color_spaces(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    spaces: &mut BTreeMap<Vec<u8>, PdfColorSpace>,
    defaults: &mut DefaultColorSpaces,
) {
    // Defaults first: a named space in the same dictionary that names a
    // device space resolves through them (ISO 32000-1 8.6.5.6).
    parse_default_color_spaces(doc, resource, defaults);
    let Ok(entries) = resource
        .get_deref(b"ColorSpace", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        if spaces.contains_key(name.as_slice()) {
            continue;
        }
        if let Some(space) = parse_color_space_with_defaults(doc, value, defaults) {
            spaces.insert(name.to_vec(), space);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PsToken {
    Number(f32),
    Op(String),
    LiteralName(String),
    ImmediateName(String),
    String(Vec<u8>),
    Proc(Vec<PsToken>),
}

/// Parses a Type 4 function body into the shared token AST.  The actual
/// execution is always the VM; the deprecated tree evaluator is only compiled
/// with feature `interp`.
pub(crate) fn parse_postscript(source: &str) -> Vec<PsToken> {
    crate::ps_vm::parse_ps_program(source).unwrap_or_default()
}

#[cfg(feature = "interp")]
#[derive(Clone, Debug)]
pub(crate) enum PsValue {
    Number(f32),
    Proc(Vec<PsToken>),
}

#[cfg(feature = "interp")]
pub(crate) fn pop_number(stack: &mut Vec<PsValue>) -> f32 {
    match stack.pop() {
        Some(PsValue::Number(value)) => value,
        _ => 0.0,
    }
}

#[cfg(feature = "interp")]
pub(crate) fn pop_proc(stack: &mut Vec<PsValue>) -> Vec<PsToken> {
    match stack.pop() {
        Some(PsValue::Proc(proc)) => proc,
        _ => Vec::new(),
    }
}

#[cfg(feature = "interp")]
pub(crate) fn eval_postscript(tokens: &[PsToken], stack: &mut Vec<PsValue>, budget: &mut usize) {
    for token in tokens {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        match token {
            PsToken::Number(value) => stack.push(PsValue::Number(*value)),
            PsToken::Proc(proc) => stack.push(PsValue::Proc(proc.clone())),
            PsToken::Op(operator) => eval_postscript_op(operator, stack, budget),
            PsToken::LiteralName(_) | PsToken::ImmediateName(_) | PsToken::String(_) => {}
        }
    }
}

#[cfg(feature = "interp")]
pub(crate) fn eval_postscript_op(operator: &str, stack: &mut Vec<PsValue>, budget: &mut usize) {
    match operator {
        "add" | "sub" | "mul" | "div" | "idiv" | "mod" | "exp" => {
            let b = pop_number(stack);
            let a = pop_number(stack);
            stack.push(PsValue::Number(match operator {
                "add" => a + b,
                "sub" => a - b,
                "mul" => a * b,
                "div" => a / b,
                "idiv" => (a / b).trunc(),
                "mod" => a.rem_euclid(b),
                _ => a.powf(b),
            }));
        }
        "neg" | "abs" | "sqrt" | "sin" | "cos" | "ln" | "log" | "floor" | "ceiling" | "round"
        | "truncate" => {
            let value = pop_number(stack);
            stack.push(PsValue::Number(match operator {
                "neg" => -value,
                "abs" => value.abs(),
                "sqrt" => value.max(0.0).sqrt(),
                "sin" => value.to_radians().sin(),
                "cos" => value.to_radians().cos(),
                "ln" => value.max(f32::MIN_POSITIVE).ln(),
                "log" => value.max(f32::MIN_POSITIVE).log10(),
                "floor" => value.floor(),
                "ceiling" => value.ceil(),
                "round" => value.round(),
                _ => value.trunc(),
            }));
        }
        "atan" => {
            let x = pop_number(stack);
            let y = pop_number(stack);
            let mut degrees = y.atan2(x).to_degrees();
            if degrees < 0.0 {
                degrees += 360.0;
            }
            stack.push(PsValue::Number(degrees));
        }
        "dup" => {
            if let Some(value) = stack.last().cloned() {
                stack.push(value);
            }
        }
        "exch" => {
            let length = stack.len();
            if length >= 2 {
                stack.swap(length - 1, length - 2);
            }
        }
        "pop" => {
            stack.pop();
        }
        "copy" => {
            let count = pop_number(stack).max(0.0) as usize;
            let length = stack.len();
            if count <= length {
                stack.extend_from_within(length - count..length);
            }
        }
        "index" => {
            let index = pop_number(stack).max(0.0) as usize;
            let length = stack.len();
            if index < length {
                let value = stack[length - 1 - index].clone();
                stack.push(value);
            }
        }
        "roll" => {
            let shift = pop_number(stack) as i32;
            let count = pop_number(stack).max(0.0) as usize;
            let length = stack.len();
            if count <= length && count > 0 {
                let start = length - count;
                let slice = &mut stack[start..];
                let shift = shift.rem_euclid(count as i32) as usize;
                slice.rotate_right(shift);
            }
        }
        "true" => stack.push(PsValue::Number(1.0)),
        "false" => stack.push(PsValue::Number(0.0)),
        "eq" | "ne" | "gt" | "ge" | "lt" | "le" | "and" | "or" | "bitshift" => {
            let b = pop_number(stack);
            let a = pop_number(stack);
            let value = match operator {
                "eq" => a == b,
                "ne" => a != b,
                "gt" => a > b,
                "ge" => a >= b,
                "lt" => a < b,
                "le" => a <= b,
                "and" => ((a as i32) & (b as i32)) != 0,
                "or" => ((a as i32) | (b as i32)) != 0,
                _ => {
                    let shift = b as i32;
                    if shift >= 0 {
                        (a as i32) << shift != 0
                    } else {
                        (a as i32) >> -shift != 0
                    }
                }
            };
            stack.push(PsValue::Number(if value { 1.0 } else { 0.0 }));
        }
        "not" => {
            let value = pop_number(stack);
            stack.push(PsValue::Number(if (value as i32) == 0 { 1.0 } else { 0.0 }));
        }
        "if" => {
            let proc = pop_proc(stack);
            let condition = pop_number(stack);
            if condition != 0.0 {
                eval_postscript(&proc, stack, budget);
            }
        }
        "ifelse" => {
            let alternate = pop_proc(stack);
            let consequent = pop_proc(stack);
            let condition = pop_number(stack);
            let proc = if condition != 0.0 {
                consequent
            } else {
                alternate
            };
            eval_postscript(&proc, stack, budget);
        }
        "exec" => {
            let proc = pop_proc(stack);
            eval_postscript(&proc, stack, budget);
        }
        "repeat" => {
            let count = pop_number(stack).max(0.0) as usize;
            let proc = pop_proc(stack);
            for _ in 0..count.min(10_000) {
                eval_postscript(&proc, stack, budget);
            }
        }
        _ => {}
    }
}

#[cfg(feature = "interp")]
fn eval_type4_legacy(program: &[PsToken], inputs: &[f32], outputs: usize) -> Vec<f32> {
    let mut stack = inputs
        .iter()
        .copied()
        .map(PsValue::Number)
        .collect::<Vec<_>>();
    let mut budget = 100_000usize;
    eval_postscript(program, &mut stack, &mut budget);
    let mut values = stack
        .into_iter()
        .filter_map(|value| match value {
            PsValue::Number(number) => Some(number),
            PsValue::Proc(_) => None,
        })
        .collect::<Vec<_>>();
    if values.len() > outputs {
        values = values.split_off(values.len() - outputs);
    }
    values.resize(outputs, 0.0);
    values
}

/// Evaluates a Type 4 function.  The VM is the only path unless the deprecated
/// `interp` feature is compiled and selected.
pub(crate) fn eval_type4(program: &[PsToken], inputs: &[f32], outputs: usize) -> Vec<f32> {
    #[cfg(feature = "interp")]
    {
        if crate::postscript_mode() == crate::PostScriptMode::Interp {
            return eval_type4_legacy(program, inputs, outputs);
        }
    }
    crate::ps_vm::eval_type4_vm(program, inputs, outputs)
}

pub(crate) fn parse_shading(
    doc: &Document,
    dict: &torcular_syntax::Dictionary,
    stream: Option<&torcular_syntax::lopdf::Stream>,
) -> Option<ShadingData> {
    // One shading parse gets a bounded cumulative VM budget plus the host
    // wall-clock deadline (when set); a pathological Type 4 program is
    // skipped instead of stalling display-list construction.
    let _budget = crate::Type4StepBudget::enter(TYPE4_SHADING_STEP_BUDGET);
    let shading_type = dict
        .get_deref(b"ShadingType", doc)
        .and_then(Object::as_i64)
        .ok()?;
    if matches!(shading_type, 4..=7) {
        return parse_mesh_shading(doc, dict, stream?, shading_type);
    }
    if shading_type == 1 {
        return parse_sampled_shading(doc, dict);
    }
    if shading_type != 2 && shading_type != 3 {
        return None;
    }
    let coords = dict
        .get_deref(b"Coords", doc)
        .and_then(Object::as_array)
        .ok()?;
    let mut values = vec![0.0f32; if shading_type == 3 { 6 } else { 4 }];
    for (slot, object) in values.iter_mut().zip(coords.iter()) {
        *slot = doc
            .dereference(object)
            .ok()
            .and_then(|(_, object)| object.as_float().ok())?;
    }
    let function = parse_function(doc, dict.get_opt(b"Function")?)?;
    let color_space = dict
        .get_opt(b"ColorSpace")
        .and_then(|object| parse_color_space(doc, object))
        .unwrap_or(PdfColorSpace::Rgb { icc: None });
    let extend = dict
        .get_deref(b"Extend", doc)
        .and_then(Object::as_array)
        .map(|array| {
            let get = |index: usize| {
                array
                    .get(index)
                    .and_then(|object| object.as_bool().ok())
                    .unwrap_or(false)
            };
            [get(0), get(1)]
        })
        .unwrap_or([false, false]);

    // pdfium samples axial/radial functions at 256 positions; a coarser
    // raster aliases stitching functions whose segments are narrower than
    // the sample step.
    let cmyk = matches!(color_space, PdfColorSpace::Cmyk { .. });
    let mut stops = Vec::with_capacity(2048);
    let mut cmyk_stops = cmyk.then(|| Vec::with_capacity(2048));
    // An ICC LUT space converts differently for another intent or BPC, so
    // keep the source components for a paint-time re-conversion.  Lab, CalRGB,
    // a matrix/TRC RGB shaper and a Gray kTRC ignore both and stay baked.
    let policy_profile = color_space.policy_profile();
    let mut source_stops = policy_profile.as_ref().map(|_| Vec::with_capacity(2048));
    let mut source_ok = true;
    for index in 0..=2047 {
        if crate::type4_budget_exhausted() {
            return None;
        }
        let t = index as f32 / 2047.0;
        let components = function.eval(t);
        if crate::type4_budget_exhausted() {
            return None;
        }
        stops.push((t, color_space.to_rgba(&components)));
        if let Some(cmyk_stops) = cmyk_stops.as_mut() {
            if let Some(tint) = cmyk_tint(&components) {
                cmyk_stops.push(tint);
            }
        }
        if let Some(source_stops) = source_stops.as_mut() {
            match color_space.profile_components(&components) {
                Some(source) => source_stops.push(source),
                None => source_ok = false,
            }
        }
    }
    if cmyk_stops
        .as_ref()
        .is_some_and(|cmyk_stops| cmyk_stops.len() != stops.len())
    {
        cmyk_stops = None;
    }
    if !source_ok
        || source_stops
            .as_ref()
            .is_some_and(|stops| stops.len() != 2048)
    {
        source_stops = None;
    }

    let kind = if shading_type == 3 {
        ShadingKind::Radial {
            start: [values[0], values[1]],
            start_radius: values[2],
            end: [values[3], values[4]],
            end_radius: values[5],
        }
    } else {
        ShadingKind::Axial {
            start: [values[0], values[1]],
            end: [values[2], values[3]],
        }
    };
    let background_components = dict
        .get_opt(b"Background")
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>()
        });
    let background = background_components
        .as_ref()
        .map(|components| color_space.to_rgba(components));
    let cmyk_background = background_components
        .as_ref()
        .filter(|_| cmyk)
        .and_then(|components| cmyk_tint(components));
    let source = match (policy_profile, source_stops) {
        (Some(profile), Some(stops)) => {
            let source_background = match background_components.as_ref() {
                Some(components) => color_space.profile_components(components),
                None => None,
            };
            // A background that cannot be resolved into the same space would
            // be lost by a paint-time re-conversion; keep the baked stops.
            if background_components.is_some() && source_background.is_none() {
                None
            } else {
                Some(ShadingSource {
                    profile,
                    stops: Arc::new(stops),
                    background: source_background,
                    pixels: None,
                })
            }
        }
        _ => None,
    };
    let bbox = dict
        .get_opt(b"BBox")
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 4).then(|| {
                Rect::new(
                    to_micro(f64::from(values[0])),
                    to_micro(f64::from(values[1])),
                    to_micro(f64::from(values[2])),
                    to_micro(f64::from(values[3])),
                )
            })
        });
    Some(ShadingData {
        matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        kind,
        stops,
        extend,
        background,
        bbox,
        cmyk_stops: cmyk_stops.map(Arc::new),
        cmyk_background,
        cmyk_pixels: None,
        icc: color_space.profile(),
        source,
    })
}

pub(crate) struct MeshBits<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) bit: usize,
}

impl<'a> MeshBits<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    pub(crate) fn read(&mut self, count: usize) -> Option<u32> {
        if count == 0 {
            return Some(0);
        }
        let mut value = 0u32;
        for _ in 0..count {
            let byte = *self.data.get(self.bit / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(value)
    }

    pub(crate) fn align(&mut self) {
        self.bit = (self.bit + 7) & !7;
    }

    pub(crate) fn has_data(&self) -> bool {
        self.bit < self.data.len() * 8
    }
}

pub(crate) struct MeshVertex {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) color: [f32; 4],
    pub(crate) cmyk: Option<[f32; 4]>,
    /// Source components behind `color` for a paint-time intent/BPC
    /// re-conversion; equals `cmyk` for an ICC CMYK space.
    pub(crate) source: Option<[f32; 4]>,
}

pub(crate) struct MeshPatch {
    pub(crate) grid: [[[f32; 2]; 4]; 4],
    pub(crate) colors: [[f32; 4]; 4],
    pub(crate) cmyk: Option<[[f32; 4]; 4]>,
    pub(crate) source: Option<[[f32; 4]; 4]>,
}

// Coons interior control points (ISO 32000-2 8.7.4.5.8), matching pdfium's
// `DrawCoonPatchMeshes` expression:
//   (-4*p0 + 6*(p1+p2) - 2*(p3+p4) + 3*(p5+p6) - p7) / 9
#[allow(clippy::too_many_arguments)]
pub(crate) fn coons_point(
    neg4: [f32; 2],
    plus6_a: [f32; 2],
    plus6_b: [f32; 2],
    neg2_a: [f32; 2],
    neg2_b: [f32; 2],
    plus3_a: [f32; 2],
    plus3_b: [f32; 2],
    neg1: [f32; 2],
) -> [f32; 2] {
    [
        (-4.0 * neg4[0] + 6.0 * (plus6_a[0] + plus6_b[0]) - 2.0 * (neg2_a[0] + neg2_b[0])
            + 3.0 * (plus3_a[0] + plus3_b[0])
            - neg1[0])
            / 9.0,
        (-4.0 * neg4[1] + 6.0 * (plus6_a[1] + plus6_b[1]) - 2.0 * (neg2_a[1] + neg2_b[1])
            + 3.0 * (plus3_a[1] + plus3_b[1])
            - neg1[1])
            / 9.0,
    ]
}

/// A patch in device pixels: the 4x4 control net and its four corner colours
/// in parameter order (bottom-left, bottom-right, top-right, top-left).
#[derive(Clone, Copy)]
pub(crate) struct DevicePatch {
    pub(crate) grid: [[[f32; 2]; 4]; 4],
    pub(crate) colors: [[f32; 4]; 4],
    /// The same four corners in the shading's DeviceCMYK components, when the
    /// mesh is painted into an isolated CMYK group.  Subdivision splits both
    /// arrays with the same weights, so the component buffer follows the RGB
    /// geometry exactly.
    pub(crate) cmyk: Option<[[f32; 4]; 4]>,
    /// The same four corners in the intent/BPC-sensitive source components,
    /// for a paint-time re-conversion of the texture.
    pub(crate) source: Option<[[f32; 4]; 4]>,
}

/// PatchDrawer (cpdf_rendershading.cpp:700-840).  A patch whose corner
/// colours differ by less than four levels along every side is filled flat:
/// its cubic outline becomes a path, and the fill covers a pixel when the
/// pixel centre is inside, which is what a full-cover fill does.  Otherwise
/// the patch is halved along the axis whose colour change is uniform, or both
/// ways when neither is, and a patch smaller than two device units is always
/// filled.  Filling the outline keeps a large patch's silhouette on its
/// Bezier boundary instead of a sampling grid.
/// The buffers one mesh rasterisation writes: RGBA for the normal path, plus
/// the DeviceCMYK components when the mesh belongs to an isolated CMYK group.
/// Both come from the same geometric decisions, so the two group buffers agree
/// pixel for pixel and `combine_cmyk` has matching alpha.
pub(crate) struct MeshSink<'a> {
    pub(crate) rgba: &'a mut [u8],
    pub(crate) cmyk: Option<&'a mut [u8]>,
    pub(crate) source: Option<&'a mut [u8]>,
}

pub(crate) fn write_mesh_pixel(pixels: &mut [u8], offset: usize, color: [f32; 4]) {
    for channel in 0..4 {
        pixels[offset + channel] = (color[channel].clamp(0.0, 1.0) * 255.0).round() as u8;
    }
}

pub(crate) fn draw_patch_mesh(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    patch: &DevicePatch,
    depth: u32,
) {
    const COLOUR_THRESHOLD: f32 = 4.0 / 255.0;
    // The stream's four corner colours run bottom-left, top-left, top-right,
    // bottom-right (the boundary walks the left edge first).
    let [bl, tl, tr, br] = patch.colors;
    let distance = |a: [f32; 4], b: [f32; 4]| -> f32 {
        (0..3)
            .map(|channel| (a[channel] - b[channel]).abs())
            .fold(0.0, f32::max)
    };
    let d_bottom = distance(br, bl);
    let d_left = distance(tl, bl);
    let d_top = distance(tl, tr);
    let d_right = distance(tr, br);
    let mut low = [f32::INFINITY; 2];
    let mut high = [f32::NEG_INFINITY; 2];
    for row in &patch.grid {
        for point in row {
            low[0] = low[0].min(point[0]);
            low[1] = low[1].min(point[1]);
            high[0] = high[0].max(point[0]);
            high[1] = high[1].max(point[1]);
        }
    }
    let small = high[0] - low[0] < 2.0 && high[1] - low[1] < 2.0;
    if small
        || depth >= 12
        || (d_bottom < COLOUR_THRESHOLD
            && d_left < COLOUR_THRESHOLD
            && d_top < COLOUR_THRESHOLD
            && d_right < COLOUR_THRESHOLD)
    {
        fill_patch_outline(
            sink,
            width,
            height,
            patch,
            bl,
            patch.cmyk.map(|colors| colors[0]),
            patch.source.map(|colors| colors[0]),
        );
        return;
    }
    if d_bottom < COLOUR_THRESHOLD && d_top < COLOUR_THRESHOLD {
        let (top, bottom) = split_patch_vertical(patch);
        draw_patch_mesh(sink, width, height, &top, depth + 1);
        draw_patch_mesh(sink, width, height, &bottom, depth + 1);
    } else if d_left < COLOUR_THRESHOLD && d_right < COLOUR_THRESHOLD {
        let (left, right) = split_patch_horizontal(patch);
        draw_patch_mesh(sink, width, height, &left, depth + 1);
        draw_patch_mesh(sink, width, height, &right, depth + 1);
    } else {
        let (top, bottom) = split_patch_vertical(patch);
        let (top_left, top_right) = split_patch_horizontal(&top);
        let (bottom_left, bottom_right) = split_patch_horizontal(&bottom);
        for child in [top_left, top_right, bottom_left, bottom_right] {
            draw_patch_mesh(sink, width, height, &child, depth + 1);
        }
    }
}

pub(crate) fn midpoint(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])]
}

pub(crate) fn split_vertical_colors(colors: &[[f32; 4]; 4]) -> ([[f32; 4]; 4], [[f32; 4]; 4]) {
    let mut top = *colors;
    let mut bottom = *colors;
    top[0] = midpoint_color(colors[0], colors[1]);
    top[3] = midpoint_color(colors[3], colors[2]);
    bottom[1] = midpoint_color(colors[0], colors[1]);
    bottom[2] = midpoint_color(colors[3], colors[2]);
    (top, bottom)
}

pub(crate) fn split_horizontal_colors(colors: &[[f32; 4]; 4]) -> ([[f32; 4]; 4], [[f32; 4]; 4]) {
    let mut left = *colors;
    let mut right = *colors;
    left[2] = midpoint_color(colors[1], colors[2]);
    left[3] = midpoint_color(colors[0], colors[3]);
    right[0] = midpoint_color(colors[0], colors[3]);
    right[1] = midpoint_color(colors[1], colors[2]);
    (left, right)
}

pub(crate) fn midpoint_color(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        0.5 * (a[0] + b[0]),
        0.5 * (a[1] + b[1]),
        0.5 * (a[2] + b[2]),
        0.5 * (a[3] + b[3]),
    ]
}

/// CubicBezierPatch::SubdivideVertical: split along the v axis (the grid's
/// rows), returning the upper and lower halves.
pub(crate) fn split_patch_vertical(patch: &DevicePatch) -> (DevicePatch, DevicePatch) {
    let mut top = *patch;
    let mut bottom = *patch;
    for column in 0..4 {
        let [p0, p1, p2, p3] = [
            patch.grid[0][column],
            patch.grid[1][column],
            patch.grid[2][column],
            patch.grid[3][column],
        ];
        let a = midpoint(p0, p1);
        let b = midpoint(p1, p2);
        let c = midpoint(p2, p3);
        let d = midpoint(a, b);
        let e = midpoint(b, c);
        let m = midpoint(d, e);
        bottom.grid[0][column] = p0;
        bottom.grid[1][column] = a;
        bottom.grid[2][column] = d;
        bottom.grid[3][column] = m;
        top.grid[0][column] = m;
        top.grid[1][column] = e;
        top.grid[2][column] = c;
        top.grid[3][column] = p3;
    }
    (top.colors, bottom.colors) = split_vertical_colors(&patch.colors);
    if let Some(cmyk) = patch.cmyk {
        let (top_cmyk, bottom_cmyk) = split_vertical_colors(&cmyk);
        top.cmyk = Some(top_cmyk);
        bottom.cmyk = Some(bottom_cmyk);
    }
    if let Some(source) = patch.source {
        let (top_source, bottom_source) = split_vertical_colors(&source);
        top.source = Some(top_source);
        bottom.source = Some(bottom_source);
    }
    (top, bottom)
}

/// CubicBezierPatch::SubdivideHorizontal: split along the u axis (columns).
pub(crate) fn split_patch_horizontal(patch: &DevicePatch) -> (DevicePatch, DevicePatch) {
    let mut left = *patch;
    let mut right = *patch;
    for row in 0..4 {
        let [p0, p1, p2, p3] = patch.grid[row];
        let a = midpoint(p0, p1);
        let b = midpoint(p1, p2);
        let c = midpoint(p2, p3);
        let d = midpoint(a, b);
        let e = midpoint(b, c);
        let m = midpoint(d, e);
        left.grid[row] = [p0, a, d, m];
        right.grid[row] = [m, e, c, p3];
    }
    (left.colors, right.colors) = split_horizontal_colors(&patch.colors);
    if let Some(cmyk) = patch.cmyk {
        let (left_cmyk, right_cmyk) = split_horizontal_colors(&cmyk);
        left.cmyk = Some(left_cmyk);
        right.cmyk = Some(right_cmyk);
    }
    if let Some(source) = patch.source {
        let (left_source, right_source) = split_horizontal_colors(&source);
        left.source = Some(left_source);
        right.source = Some(right_source);
    }
    (left, right)
}

/// Flatten a cubic Bezier, appending every point after the start.
pub(crate) fn flatten_cubic(control: [[f32; 2]; 4], depth: u32, out: &mut Vec<[f32; 2]>) {
    let chord = [control[3][0] - control[0][0], control[3][1] - control[0][1]];
    let length = (chord[0] * chord[0] + chord[1] * chord[1]).sqrt();
    let deviation = |point: [f32; 2]| -> f32 {
        if length < 1e-6 {
            ((point[0] - control[0][0]).powi(2) + (point[1] - control[0][1]).powi(2)).sqrt()
        } else {
            let dx = point[0] - control[0][0];
            let dy = point[1] - control[0][1];
            (chord[0] * dy - chord[1] * dx).abs() / length
        }
    };
    if depth >= 10 || deviation(control[1]).max(deviation(control[2])) <= 0.25 {
        out.push(control[3]);
        return;
    }
    let a = midpoint(control[0], control[1]);
    let b = midpoint(control[1], control[2]);
    let c = midpoint(control[2], control[3]);
    let d = midpoint(a, b);
    let e = midpoint(b, c);
    let m = midpoint(d, e);
    flatten_cubic([control[0], a, d, m], depth + 1, out);
    flatten_cubic([m, e, c, control[3]], depth + 1, out);
}

/// Fill the patch's cubic boundary as one flat colour, a pixel at a time when
/// its centre is inside (non-zero winding), like a full-cover path fill.
pub(crate) fn fill_patch_outline(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    patch: &DevicePatch,
    color: [f32; 4],
    cmyk: Option<[f32; 4]>,
    source: Option<[f32; 4]>,
) {
    let grid = &patch.grid;
    let control = [
        grid[0][0], grid[0][1], grid[0][2], grid[0][3], grid[1][3], grid[2][3], grid[3][3],
        grid[3][2], grid[3][1], grid[3][0], grid[2][0], grid[1][0],
    ];
    let mut polygon = Vec::with_capacity(64);
    polygon.push(control[0]);
    for segment in 0..4 {
        let base = segment * 3;
        let end = if segment == 3 {
            control[0]
        } else {
            control[base + 3]
        };
        flatten_cubic(
            [control[base], control[base + 1], control[base + 2], end],
            0,
            &mut polygon,
        );
    }
    fill_patch_polygon(sink, width, height, &polygon, color, cmyk, source);
}

pub(crate) fn fill_patch_polygon(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    polygon: &[[f32; 2]],
    color: [f32; 4],
    cmyk: Option<[f32; 4]>,
    source: Option<[f32; 4]>,
) {
    if width == 0 || height == 0 || polygon.len() < 3 {
        return;
    }
    let mut low_y = f32::INFINITY;
    let mut high_y = f32::NEG_INFINITY;
    for point in polygon {
        low_y = low_y.min(point[1]);
        high_y = high_y.max(point[1]);
    }
    let first = low_y.max(0.0).floor() as usize;
    let last = high_y.min(height as f32 - 1.0).ceil().max(0.0) as usize;
    let mut crossings: Vec<(f32, i32)> = Vec::new();
    for y in first..=last {
        let scan = y as f32 + 0.5;
        crossings.clear();
        for index in 0..polygon.len() {
            let a = polygon[index];
            let b = polygon[(index + 1) % polygon.len()];
            if (a[1] <= scan) == (b[1] <= scan) {
                continue;
            }
            let t = (scan - a[1]) / (b[1] - a[1]);
            crossings.push((a[0] + t * (b[0] - a[0]), if b[1] > a[1] { 1 } else { -1 }));
        }
        crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut winding = 0;
        for index in 0..crossings.len().saturating_sub(1) {
            winding += crossings[index].1;
            if winding == 0 {
                continue;
            }
            // A full-cover fill keeps the rasteriser's span, so a pixel the
            // path merely touches is painted at full coverage, not only one
            // whose centre is inside.
            let start = crossings[index].0.floor().max(0.0) as usize;
            let end = crossings[index + 1].0.ceil().max(0.0) as usize;
            for x in start..end.min(width) {
                let offset = (y * width + x) * 4;
                write_mesh_pixel(sink.rgba, offset, color);
                if let (Some(buffer), Some(cmyk)) = (sink.cmyk.as_deref_mut(), cmyk) {
                    write_mesh_pixel(buffer, offset, cmyk);
                }
                if let (Some(buffer), Some(source)) = (sink.source.as_deref_mut(), source) {
                    write_mesh_pixel(buffer, offset, source);
                }
            }
        }
    }
    // full_cover paints a cell whose centre is outside but which the path
    // crosses; the centre scanline above cannot see such a sliver, so walk
    // every cell each outline segment passes through.
    for index in 0..polygon.len() {
        let a = polygon[index];
        let b = polygon[(index + 1) % polygon.len()];
        paint_edge_cells(sink, width, height, a, b, color, cmyk, source);
    }
}

/// Paints every pixel cell a line segment passes through (voxel traversal).
pub(crate) fn paint_edge_cells(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    a: [f32; 2],
    b: [f32; 2],
    color: [f32; 4],
    cmyk: Option<[f32; 4]>,
    source: Option<[f32; 4]>,
) {
    let mut x = a[0].floor() as i64;
    let mut y = a[1].floor() as i64;
    let end_x = b[0].floor() as i64;
    let end_y = b[1].floor() as i64;
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let step_x = if dx > 0.0 {
        1
    } else if dx < 0.0 {
        -1
    } else {
        0
    };
    let step_y = if dy > 0.0 {
        1
    } else if dy < 0.0 {
        -1
    } else {
        0
    };
    let delta_x = if dx != 0.0 {
        1.0 / dx.abs()
    } else {
        f32::INFINITY
    };
    let delta_y = if dy != 0.0 {
        1.0 / dy.abs()
    } else {
        f32::INFINITY
    };
    let next_x = |x: i64| if step_x > 0 { x as f32 + 1.0 } else { x as f32 };
    let next_y = |y: i64| if step_y > 0 { y as f32 + 1.0 } else { y as f32 };
    let mut max_x = if step_x != 0 {
        (next_x(x) - a[0]) / dx
    } else {
        f32::INFINITY
    };
    let mut max_y = if step_y != 0 {
        (next_y(y) - a[1]) / dy
    } else {
        f32::INFINITY
    };
    let mut paint = |x: i64, y: i64| {
        if x < 0 || y < 0 || x >= width as i64 || y >= height as i64 {
            return;
        }
        // A segment that only touches a cell corner has zero area there; AGG
        // leaves it unpainted, so do not turn a corner touch into a pixel.
        if !segment_hits_cell(a, b, x, y) {
            return;
        }
        let offset = (y as usize * width + x as usize) * 4;
        write_mesh_pixel(sink.rgba, offset, color);
        if let (Some(buffer), Some(cmyk)) = (sink.cmyk.as_deref_mut(), cmyk) {
            write_mesh_pixel(buffer, offset, cmyk);
        }
        if let (Some(buffer), Some(source)) = (sink.source.as_deref_mut(), source) {
            write_mesh_pixel(buffer, offset, source);
        }
    };
    paint(x, y);
    let steps = (end_x - x).abs() + (end_y - y).abs() + 2;
    for _ in 0..steps {
        if x == end_x && y == end_y {
            break;
        }
        if max_x < max_y {
            x += step_x;
            max_x += delta_x;
        } else {
            y += step_y;
            max_y += delta_y;
        }
        paint(x, y);
    }
}

/// Liang-Barsky clip: whether the segment covers any length of the cell.
pub(crate) fn segment_hits_cell(a: [f32; 2], b: [f32; 2], x: i64, y: i64) -> bool {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let mut enter = 0.0f32;
    let mut leave = 1.0f32;
    let mut clip = |p: f32, q: f32| -> bool {
        if p == 0.0 {
            return q >= 0.0;
        }
        let r = q / p;
        if p < 0.0 {
            if r > leave {
                return false;
            }
            enter = enter.max(r);
        } else {
            if r < enter {
                return false;
            }
            leave = leave.min(r);
        }
        true
    };
    let left = x as f32;
    let top = y as f32;
    if !clip(-dx, a[0] - left)
        || !clip(dx, left + 1.0 - a[0])
        || !clip(-dy, a[1] - top)
        || !clip(dy, top + 1.0 - a[1])
    {
        return false;
    }
    leave - enter > 1e-4
}

/// pdfium's mesh rasteriser (`DrawGouraud`, cpdf_rendershading.cpp:357-456):
/// a scanline fill with binary coverage.  The scanline is the integer row (not
/// a pixel centre), the span runs from `floor(left)` to `ceil(right)`, and the
/// colour is interpolated along the two edges of the row and then across the
/// span with truncating quantisation.  Adjacent triangles therefore overlap by
/// a pixel instead of leaving a seam, and the silhouette reaches one pixel
/// further out than a coverage-correct fill — which is what the reference
/// paints.
pub(crate) fn draw_mesh_triangle(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    tri: [(f32, f32); 3],
    colors: [[f32; 4]; 3],
    cmyk_colors: Option<[[f32; 4]; 3]>,
    source_colors: Option<[[f32; 4]; 3]>,
) {
    let min_y = tri[0].1.min(tri[1].1).min(tri[2].1);
    let max_y = tri[0].1.max(tri[1].1).max(tri[2].1);
    if min_y == max_y || height == 0 || width == 0 {
        return;
    }
    let min_yi = (min_y.floor() as i64).max(0);
    let max_yi = (max_y.ceil() as i64).min(height as i64 - 1);
    let intersect = |y: f32, first: (f32, f32), second: (f32, f32)| -> Option<f32> {
        if first.1 == second.1 {
            return None;
        }
        if (first.1 < second.1 && (y < first.1 || y > second.1))
            || (first.1 >= second.1 && (y < second.1 || y > first.1))
        {
            return None;
        }
        Some(first.0 + (second.0 - first.0) * (y - first.1) / (second.1 - first.1))
    };
    for yi in min_yi..=max_yi {
        let y = yi as f32;
        let mut xs = [0.0f32; 3];
        let mut rgba = [[0.0f32, 0.0, 0.0, 1.0]; 3];
        let mut cmyk = [[0.0f32; 4]; 3];
        let mut source = [[0.0f32; 4]; 3];
        let mut count = 0usize;
        for i in 0..3 {
            let first = tri[i];
            let second = tri[(i + 1) % 3];
            let Some(x) = intersect(y, first, second) else {
                continue;
            };
            let distance = (y - first.1) / (second.1 - first.1);
            for channel in 0..4 {
                rgba[count][channel] = colors[i][channel]
                    + (colors[(i + 1) % 3][channel] - colors[i][channel]) * distance;
                if let Some(cmyk_colors) = &cmyk_colors {
                    cmyk[count][channel] = cmyk_colors[i][channel]
                        + (cmyk_colors[(i + 1) % 3][channel] - cmyk_colors[i][channel]) * distance;
                }
                if let Some(source_colors) = &source_colors {
                    source[count][channel] = source_colors[i][channel]
                        + (source_colors[(i + 1) % 3][channel] - source_colors[i][channel])
                            * distance;
                }
            }
            xs[count] = x;
            count += 1;
        }
        if count != 2 {
            continue;
        }
        let (min_x, max_x, start_index, end_index) = if xs[0] < xs[1] {
            (xs[0].floor(), xs[1].ceil(), 0usize, 1usize)
        } else {
            (xs[1].floor(), xs[0].ceil(), 1usize, 0usize)
        };
        let min_x = min_x as i64;
        let max_x = max_x as i64;
        let start_x = min_x.clamp(0, width as i64) as usize;
        let end_x = max_x.clamp(0, width as i64) as usize;
        let range_x = max_x - min_x;
        if range_x <= 0 || start_x >= end_x {
            continue;
        }
        let mut unit = [0.0f32; 4];
        let mut value = [0.0f32; 4];
        for channel in 0..4 {
            unit[channel] =
                (rgba[end_index][channel] - rgba[start_index][channel]) / range_x as f32;
            value[channel] =
                rgba[start_index][channel] + (start_x as i64 - min_x) as f32 * unit[channel];
        }
        let mut cmyk_unit = [0.0f32; 4];
        let mut cmyk_value = [0.0f32; 4];
        if cmyk_colors.is_some() {
            for channel in 0..4 {
                cmyk_unit[channel] =
                    (cmyk[end_index][channel] - cmyk[start_index][channel]) / range_x as f32;
                cmyk_value[channel] = cmyk[start_index][channel]
                    + (start_x as i64 - min_x) as f32 * cmyk_unit[channel];
            }
        }
        let mut source_unit = [0.0f32; 4];
        let mut source_value = [0.0f32; 4];
        if source_colors.is_some() {
            for channel in 0..4 {
                source_unit[channel] =
                    (source[end_index][channel] - source[start_index][channel]) / range_x as f32;
                source_value[channel] = source[start_index][channel]
                    + (start_x as i64 - min_x) as f32 * source_unit[channel];
            }
        }
        let mut cmyk_buffer = match (sink.cmyk.as_deref_mut(), cmyk_colors.is_some()) {
            (Some(buffer), true) => Some(buffer),
            _ => None,
        };
        let mut source_buffer = match (sink.source.as_deref_mut(), source_colors.is_some()) {
            (Some(buffer), true) => Some(buffer),
            _ => None,
        };
        for x in start_x..end_x {
            let index = (yi as usize * width + x) * 4;
            for channel in 0..4 {
                value[channel] += unit[channel];
            }
            for channel in 0..3 {
                sink.rgba[index + channel] = (value[channel].clamp(0.0, 1.0) * 255.0) as u8;
            }
            sink.rgba[index + 3] = 255;
            if let Some(buffer) = cmyk_buffer.as_deref_mut() {
                for channel in 0..4 {
                    cmyk_value[channel] += cmyk_unit[channel];
                    buffer[index + channel] = (cmyk_value[channel].clamp(0.0, 1.0) * 255.0) as u8;
                }
            }
            if let Some(buffer) = source_buffer.as_deref_mut() {
                for channel in 0..4 {
                    source_value[channel] += source_unit[channel];
                    buffer[index + channel] = (source_value[channel].clamp(0.0, 1.0) * 255.0) as u8;
                }
            }
        }
    }
}

pub(crate) fn parse_mesh_shading(
    doc: &Document,
    dict: &torcular_syntax::Dictionary,
    stream: &torcular_syntax::lopdf::Stream,
    shading_type: i64,
) -> Option<ShadingData> {
    let data = stream.get_plain_content().ok()?;
    let bits_per_coordinate = dict
        .get_deref(b"BitsPerCoordinate", doc)
        .and_then(Object::as_i64)
        .ok()? as usize;
    let bits_per_component = dict
        .get_deref(b"BitsPerComponent", doc)
        .and_then(Object::as_i64)
        .ok()? as usize;
    let bits_per_flag = dict
        .get_deref(b"BitsPerFlag", doc)
        .and_then(Object::as_i64)
        .ok()
        .unwrap_or(8) as usize;
    if bits_per_coordinate == 0
        || bits_per_coordinate > 32
        || bits_per_component == 0
        || bits_per_component > 32
        || bits_per_flag == 0
        || bits_per_flag > 8
    {
        return None;
    }
    let color_space = dict
        .get_opt(b"ColorSpace")
        .and_then(|object| parse_color_space(doc, object))
        .unwrap_or(PdfColorSpace::Rgb { icc: None });
    let cmyk = matches!(color_space, PdfColorSpace::Cmyk { .. });
    let function = dict
        .get_opt(b"Function")
        .and_then(|object| parse_function(doc, object));
    let color_components = if function.is_some() {
        1
    } else {
        color_space.components()
    };
    let decode = numeric_array(doc, dict.get_opt(b"Decode")?)?;
    if decode.len() < 4 + color_components * 2 {
        return None;
    }
    let scaled = |raw: u32, bits: usize, low: f32, high: f32| -> f32 {
        let maximum = if bits >= 32 {
            u32::MAX as f64
        } else {
            ((1u64 << bits) - 1) as f64
        };
        if maximum <= 0.0 {
            low
        } else {
            low + (raw as f64 / maximum) as f32 * (high - low)
        }
    };
    let read_coordinates = |reader: &mut MeshBits<'_>| -> Option<(f32, f32)> {
        let x = scaled(
            reader.read(bits_per_coordinate)?,
            bits_per_coordinate,
            decode[0],
            decode[1],
        );
        let y = scaled(
            reader.read(bits_per_coordinate)?,
            bits_per_coordinate,
            decode[2],
            decode[3],
        );
        Some((x, y))
    };
    let policy_profile = color_space.policy_profile();
    let read_color =
        |reader: &mut MeshBits<'_>| -> Option<([f32; 4], Option<[f32; 4]>, Option<[f32; 4]>)> {
            let mut components = Vec::with_capacity(color_components);
            for index in 0..color_components {
                components.push(scaled(
                    reader.read(bits_per_component)?,
                    bits_per_component,
                    decode[4 + index * 2],
                    decode[5 + index * 2],
                ));
            }
            let components = if let Some(function) = &function {
                function.eval_inputs(&components)
            } else {
                components
            };
            if crate::type4_budget_exhausted() {
                return None;
            }
            let tint = if cmyk { cmyk_tint(&components) } else { None };
            let source = if policy_profile.is_some() {
                color_space.profile_components(&components)
            } else {
                None
            };
            Some((color_space.to_rgba(&components), tint, source))
        };
    let read_vertex = |reader: &mut MeshBits<'_>, with_flag: bool| -> Option<(u8, MeshVertex)> {
        let flag = if with_flag {
            reader.read(bits_per_flag)? as u8
        } else {
            0
        };
        let (x, y) = read_coordinates(reader)?;
        let (color, cmyk, source) = read_color(reader)?;
        Some((
            flag,
            MeshVertex {
                x,
                y,
                color,
                cmyk,
                source,
            },
        ))
    };

    let mut reader = MeshBits::new(&data);
    let mut vertices = Vec::new();
    let mut triangles: Vec<[usize; 3]> = Vec::new();
    let mut patches: Vec<MeshPatch> = Vec::new();
    if matches!(shading_type, 6 | 7) {
        // Patch meshes carry one flag per patch, then either 12 (Coons) or
        // 16 (tensor-product) coordinate pairs and 2 or 4 corner colours.
        let point_count = if shading_type == 7 { 16 } else { 12 };
        let mut boundary = [[0.0f32; 2]; 16];
        let mut corners = [[0.0f32; 4]; 4];
        let mut corners_cmyk = [[0.0f32; 4]; 4];
        let mut corners_source = [[0.0f32; 4]; 4];
        // Whether every corner has source components; a corner the profile
        // cannot resolve keeps the texture baked.
        let mut corners_source_ok = policy_profile.is_some();
        let mut have_patch = false;
        while reader.has_data() && patches.len() < 1024 {
            let Some(raw_flag) = reader.read(bits_per_flag) else {
                break;
            };
            let flag = (raw_flag & 3) as usize;
            if flag != 0 {
                if !have_patch {
                    break;
                }
                let old_boundary = boundary;
                let old_corners = corners;
                let old_corners_cmyk = corners_cmyk;
                let old_corners_source = corners_source;
                let old_corners_source_ok = corners_source_ok;
                for index in 0..4 {
                    boundary[index] = old_boundary[(flag * 3 + index) % 12];
                }
                corners[0] = old_corners[flag];
                corners[1] = old_corners[(flag + 1) % 4];
                corners_cmyk[0] = old_corners_cmyk[flag];
                corners_cmyk[1] = old_corners_cmyk[(flag + 1) % 4];
                corners_source[0] = old_corners_source[flag];
                corners_source[1] = old_corners_source[(flag + 1) % 4];
                corners_source_ok = old_corners_source_ok;
            } else {
                corners_source_ok = policy_profile.is_some();
            }
            let mut complete = true;
            let first_point = if flag == 0 { 0 } else { 4 };
            for point in boundary.iter_mut().take(point_count).skip(first_point) {
                match read_coordinates(&mut reader) {
                    Some((x, y)) => *point = [x, y],
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if !complete {
                break;
            }
            let first_color = if flag == 0 { 0 } else { 2 };
            for (index, color) in corners.iter_mut().enumerate().skip(first_color) {
                match read_color(&mut reader) {
                    Some((value, tint, source)) => {
                        *color = value;
                        if let Some(tint) = tint {
                            corners_cmyk[index] = tint;
                        }
                        if let Some(source) = source {
                            corners_source[index] = source;
                        } else {
                            corners_source_ok = false;
                        }
                    }
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if !complete {
                break;
            }
            // rows run bottom-to-top, columns left-to-right.
            let mut grid = [[[0.0f32; 2]; 4]; 4];
            grid[0][0] = boundary[0];
            grid[1][0] = boundary[1];
            grid[2][0] = boundary[2];
            grid[3][0] = boundary[3];
            grid[3][1] = boundary[4];
            grid[3][2] = boundary[5];
            grid[3][3] = boundary[6];
            grid[2][3] = boundary[7];
            grid[1][3] = boundary[8];
            grid[0][3] = boundary[9];
            grid[0][2] = boundary[10];
            grid[0][1] = boundary[11];
            if shading_type == 7 {
                grid[1][1] = boundary[12];
                grid[2][1] = boundary[13];
                grid[2][2] = boundary[14];
                grid[1][2] = boundary[15];
            } else {
                grid[1][1] = coons_point(
                    grid[0][0], grid[1][0], grid[0][1], grid[3][0], grid[0][3], grid[1][3],
                    grid[3][1], grid[3][3],
                );
                grid[2][1] = coons_point(
                    grid[3][0], grid[2][0], grid[3][1], grid[0][0], grid[3][3], grid[2][3],
                    grid[0][1], grid[0][3],
                );
                grid[1][2] = coons_point(
                    grid[0][3], grid[1][3], grid[0][2], grid[3][3], grid[0][0], grid[1][0],
                    grid[3][2], grid[3][0],
                );
                grid[2][2] = coons_point(
                    grid[3][3], grid[2][3], grid[3][2], grid[0][3], grid[3][0], grid[0][2],
                    grid[2][0], grid[0][0],
                );
            }
            for row in &grid {
                for point in row {
                    vertices.push(MeshVertex {
                        x: point[0],
                        y: point[1],
                        color: corners[0],
                        cmyk: cmyk.then_some(corners_cmyk[0]),
                        source: corners_source_ok.then_some(corners_source[0]),
                    });
                }
            }
            patches.push(MeshPatch {
                grid,
                colors: corners,
                cmyk: cmyk.then_some(corners_cmyk),
                source: corners_source_ok.then_some(corners_source),
            });
            have_patch = true;
        }
    } else if shading_type == 4 {
        let mut indices: Vec<usize> = Vec::new();
        let mut vertices_left = 0usize;
        while reader.has_data() && vertices.len() < 200_000 {
            let Some((flag, vertex)) = read_vertex(&mut reader, true) else {
                break;
            };
            if vertices_left == 0 {
                match flag {
                    0 => vertices_left = 3,
                    1 if indices.len() >= 2 => {
                        let length = indices.len();
                        let a = indices[length - 2];
                        let b = indices[length - 1];
                        indices.push(a);
                        indices.push(b);
                        vertices_left = 1;
                    }
                    2 if indices.len() >= 3 => {
                        let length = indices.len();
                        let a = indices[length - 3];
                        let b = indices[length - 1];
                        indices.push(a);
                        indices.push(b);
                        vertices_left = 1;
                    }
                    _ => break,
                }
            }
            indices.push(vertices.len());
            vertices.push(vertex);
            vertices_left = vertices_left.saturating_sub(1);
            reader.align();
        }
        for triangle in indices.as_chunks::<3>().0 {
            triangles.push([triangle[0], triangle[1], triangle[2]]);
        }
    } else {
        let vertices_per_row = dict
            .get_deref(b"VerticesPerRow", doc)
            .and_then(Object::as_i64)
            .ok()
            .unwrap_or(0) as usize;
        if vertices_per_row < 2 {
            return None;
        }
        while reader.has_data() && vertices.len() < 200_000 {
            let Some((_, vertex)) = read_vertex(&mut reader, false) else {
                break;
            };
            vertices.push(vertex);
        }
        let rows = vertices.len() / vertices_per_row;
        for row in 0..rows.saturating_sub(1) {
            for column in 0..vertices_per_row.saturating_sub(1) {
                let base = row * vertices_per_row + column;
                triangles.push([base, base + 1, base + vertices_per_row]);
                triangles.push([
                    base + 1,
                    base + vertices_per_row + 1,
                    base + vertices_per_row,
                ]);
            }
        }
    }
    if vertices.is_empty() && patches.is_empty() {
        return None;
    }
    let bbox = dict
        .get_opt(b"BBox")
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 4).then(|| {
                Rect::new(
                    to_micro(f64::from(values[0])),
                    to_micro(f64::from(values[1])),
                    to_micro(f64::from(values[2])),
                    to_micro(f64::from(values[3])),
                )
            })
        });
    let bounds = bbox.unwrap_or_else(|| {
        let mut low_x = f32::INFINITY;
        let mut low_y = f32::INFINITY;
        let mut high_x = f32::NEG_INFINITY;
        let mut high_y = f32::NEG_INFINITY;
        for vertex in &vertices {
            low_x = low_x.min(vertex.x);
            low_y = low_y.min(vertex.y);
            high_x = high_x.max(vertex.x);
            high_y = high_y.max(vertex.y);
        }
        for patch in &patches {
            for row in &patch.grid {
                for point in row {
                    low_x = low_x.min(point[0]);
                    low_y = low_y.min(point[1]);
                    high_x = high_x.max(point[0]);
                    high_y = high_y.max(point[1]);
                }
            }
        }
        Rect::new(
            to_micro(f64::from(low_x)),
            to_micro(f64::from(low_y)),
            to_micro(f64::from(high_x)),
            to_micro(f64::from(high_y)),
        )
    });
    if bounds.width() <= 0 || bounds.height() <= 0 {
        return None;
    }
    // Mesh coordinates are often normalized to a 0..1 square; a texture at
    // one sample per shading unit would collapse the mesh to a solid colour.
    // One texture pixel per point, exactly like the reference's device-space
    // bitmap; only a mesh whose bounds are already tiny (normalised to a 0..1
    // square) is upsampled, or it would collapse to a handful of samples.
    let width = ((bounds.width() as f64 / 1_000_000.0).ceil() as usize)
        .max(128)
        .clamp(1, 512);
    let height = ((bounds.height() as f64 / 1_000_000.0).ceil() as usize)
        .max(128)
        .clamp(1, 512);
    let mut pixels = vec![0u8; width * height * 4];
    let background_components = dict
        .get_opt(b"Background")
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>()
        });
    let background = background_components
        .as_ref()
        .map(|components| color_space.to_rgba(components));
    let background_cmyk = background_components
        .as_ref()
        .filter(|_| cmyk)
        .and_then(|components| cmyk_tint(components));
    let mesh_cmyk_ready = cmyk
        && patches.iter().all(|patch| patch.cmyk.is_some())
        && triangles
            .iter()
            .all(|triangle| triangle.iter().all(|index| vertices[*index].cmyk.is_some()));
    let mesh_source_ready = policy_profile.is_some()
        && width * height <= SHADING_SOURCE_PIXEL_LIMIT
        && patches.iter().all(|patch| patch.source.is_some())
        && triangles.iter().all(|triangle| {
            triangle
                .iter()
                .all(|index| vertices[*index].source.is_some())
        });
    let mut cmyk_pixels = mesh_cmyk_ready.then(|| vec![0u8; width * height * 4]);
    let mut source_pixels = mesh_source_ready.then(|| vec![0u8; width * height * 4]);
    if let Some(background) = background {
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel[0] = (background[0].clamp(0.0, 1.0) * 255.0).round() as u8;
            pixel[1] = (background[1].clamp(0.0, 1.0) * 255.0).round() as u8;
            pixel[2] = (background[2].clamp(0.0, 1.0) * 255.0).round() as u8;
            pixel[3] = 255;
        }
    }
    if let (Some(buffer), Some(background)) = (cmyk_pixels.as_mut(), background_cmyk) {
        for pixel in buffer.as_chunks_mut::<4>().0 {
            for channel in 0..4 {
                pixel[channel] = (background[channel].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
    }
    let background_source = background_components
        .as_ref()
        .and_then(|components| color_space.profile_components(components));
    if let (Some(buffer), Some(background)) = (source_pixels.as_mut(), background_source) {
        for pixel in buffer.as_chunks_mut::<4>().0 {
            for channel in 0..4 {
                pixel[channel] = (background[channel].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
    }
    let to_pixel = |x: f32, y: f32| -> (f32, f32) {
        (
            (x - bounds.left as f32 / 1_000_000.0) / (bounds.width() as f32 / 1_000_000.0)
                * width as f32,
            (bounds.top as f32 / 1_000_000.0 - y) / (bounds.height() as f32 / 1_000_000.0)
                * height as f32,
        )
    };
    // Types 6 and 7 are drawn the way DrawCoonPatchMeshes does: one patch at a
    // time in device space, subdivided by colour and filled through its cubic
    // boundary, so the silhouette follows the curve instead of a sampling
    // grid (PatchDrawer, cpdf_rendershading.cpp:700-840).
    {
        let mut sink = MeshSink {
            rgba: &mut pixels,
            cmyk: cmyk_pixels.as_deref_mut(),
            source: source_pixels.as_deref_mut(),
        };
        for patch in &patches {
            let mut device = DevicePatch {
                grid: [[[0.0; 2]; 4]; 4],
                colors: patch.colors,
                cmyk: patch.cmyk,
                source: patch.source,
            };
            for row in 0..4 {
                for column in 0..4 {
                    let (x, y) = to_pixel(patch.grid[row][column][0], patch.grid[row][column][1]);
                    device.grid[row][column] = [x, y];
                }
            }
            draw_patch_mesh(&mut sink, width, height, &device, 0);
        }
        // Types 4 and 5 feed triangles straight from the stream, and pdfium
        // rasterises them with DrawGouraud's scanline rule.
        for [a, b, c] in triangles {
            let tri = [
                to_pixel(vertices[a].x, vertices[a].y),
                to_pixel(vertices[b].x, vertices[b].y),
                to_pixel(vertices[c].x, vertices[c].y),
            ];
            let colors = [vertices[a].color, vertices[b].color, vertices[c].color];
            let cmyk_colors = if mesh_cmyk_ready {
                Some([
                    vertices[a].cmyk.expect("checked above"),
                    vertices[b].cmyk.expect("checked above"),
                    vertices[c].cmyk.expect("checked above"),
                ])
            } else {
                None
            };
            let source_colors = if mesh_source_ready {
                Some([
                    vertices[a].source.expect("checked above"),
                    vertices[b].source.expect("checked above"),
                    vertices[c].source.expect("checked above"),
                ])
            } else {
                None
            };
            draw_mesh_triangle(
                &mut sink,
                width,
                height,
                tri,
                colors,
                cmyk_colors,
                source_colors,
            );
        }
    }
    let source = match policy_profile {
        Some(profile) => {
            // A background that cannot be resolved into the profile's space
            // would be lost by a paint-time re-conversion; keep the baked
            // texture in that case.
            if background_components.is_some() && background_source.is_none() {
                None
            } else {
                Some(ShadingSource {
                    profile,
                    stops: Arc::new(Vec::new()),
                    background: background_source,
                    pixels: source_pixels.map(Arc::new),
                })
            }
        }
        None => None,
    };
    Some(ShadingData {
        matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        kind: ShadingKind::Sampled {
            bounds,
            clip: bbox,
            background,
            width: width as u32,
            height: height as u32,
            bottom_up: false,
            pixels: Arc::new(pixels),
        },
        stops: Vec::new(),
        extend: [false, false],
        background: None,
        bbox: None,
        cmyk_stops: None,
        cmyk_background: background_cmyk,
        cmyk_pixels: cmyk_pixels.map(Arc::new),
        source,
        icc: color_space.profile(),
    })
}

/// Whether a sampled shading's pixmap rows must be flipped when it is drawn.
///
/// Row 0 of the buffer holds the domain's y minimum (parse_sampled_shading
/// fills it bottom-up), while the renderer places row 0 at the top of the
/// device box unless `flip_y` is set.  A positive y scale means domain +y
/// points up, so the minimum row belongs at the bottom and the pixmap has to
/// be flipped; a negative scale already lands row 0 at the top.  pdfium
/// states the same thing the other way round: it fills its bitmap rows in
/// device order, with the y flip folded into mtObject2Bitmap
/// (cpdf_rendershading.cpp DrawFuncShading:277-330).
///
/// `combined` must be the mapping whose y direction the rows follow: the
/// pattern matrix for a /PatternType 2, the content CTM for `sh`.  The
/// page -> device flip is *not* part of it (the shading bitmap carries the
/// same flip, so the two cancel).
pub(crate) fn shading_flip_y(shading: &ShadingData, combined: &Matrix) -> bool {
    match &shading.kind {
        ShadingKind::Sampled {
            bottom_up: true, ..
        } => sampled_flip_y(&shading.matrix, combined),
        // A mesh rasterises with row 0 at the top of its bounds, so it only
        // needs the flip when the mapping itself turns the page upside down.
        _ => combined.d < 0.0,
    }
}

pub(crate) fn sampled_flip_y(matrix: &[f32; 6], combined: &Matrix) -> bool {
    let domain_to_shading = Matrix::new(
        f64::from(matrix[0]),
        f64::from(matrix[1]),
        f64::from(matrix[2]),
        f64::from(matrix[3]),
        f64::from(matrix[4]),
        f64::from(matrix[5]),
    );
    domain_to_shading.then(*combined).d > 0.0
}

pub(crate) fn parse_sampled_shading(
    doc: &Document,
    dict: &torcular_syntax::Dictionary,
) -> Option<ShadingData> {
    let domain = dict
        .get_opt(b"Domain")
        .and_then(|object| numeric_array(doc, object))
        .unwrap_or_else(|| vec![0.0, 1.0, 0.0, 1.0]);
    if domain.len() < 4 {
        return None;
    }
    let matrix = dict
        .get_opt(b"Matrix")
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 6).then(|| {
                Matrix::new(
                    f64::from(values[0]),
                    f64::from(values[1]),
                    f64::from(values[2]),
                    f64::from(values[3]),
                    f64::from(values[4]),
                    f64::from(values[5]),
                )
            })
        })
        .unwrap_or(Matrix::IDENTITY);
    let bounds = transform_bbox(
        matrix,
        domain[0] as f64,
        domain[2] as f64,
        domain[1] as f64,
        domain[3] as f64,
    );
    let clip = dict
        .get_opt(b"BBox")
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 4).then(|| {
                Rect::new(
                    to_micro(f64::from(values[0])),
                    to_micro(f64::from(values[1])),
                    to_micro(f64::from(values[2])),
                    to_micro(f64::from(values[3])),
                )
            })
        });
    let functions = match dict.get_opt(b"Function")? {
        Object::Array(array) => array
            .iter()
            .filter_map(|function| parse_function(doc, function))
            .collect::<Vec<_>>(),
        function => vec![parse_function(doc, function)?],
    };
    if functions.is_empty() {
        return None;
    }
    let color_space = dict
        .get_opt(b"ColorSpace")
        .and_then(|object| parse_color_space(doc, object))
        .unwrap_or(PdfColorSpace::Rgb { icc: None });
    let steps_x = ((bounds.width() as f64 / 1_000_000.0).ceil() as usize)
        .max(128)
        .clamp(1, 512);
    let steps_y = ((bounds.height() as f64 / 1_000_000.0).ceil() as usize)
        .max(128)
        .clamp(1, 512);
    let width = steps_x + 1;
    let height = steps_y + 1;
    let cmyk = matches!(color_space, PdfColorSpace::Cmyk { .. });
    let policy_profile = color_space.policy_profile();
    let keep_source = policy_profile.is_some() && width * height <= SHADING_SOURCE_PIXEL_LIMIT;
    let mut source_pixels = keep_source.then(|| Vec::with_capacity(width * height * 4));
    let mut source_ok = keep_source;
    let mut pixels = Vec::with_capacity(width * height * 4);
    let mut cmyk_pixels = cmyk.then(|| Vec::with_capacity(width * height * 4));
    // A direct Type 4 function can evaluate the complete sample lattice in
    // one host batch (wasm-JIT or another executor).  If the hook is absent
    // or rejects the program, the loop below uses the interpreter as before.
    let mut batch_components = None;
    let mut batch_outputs = 0usize;
    if functions.len() == 1 && functions[0].batch_inputs() == Some(2) {
        if let Some(outputs) = functions[0].batch_outputs() {
            let mut inputs = Vec::with_capacity(width * height * 2);
            for row in 0..height {
                let y = domain[2] as f64
                    + (domain[3] as f64 - domain[2] as f64) * row as f64 / steps_y as f64;
                for column in 0..width {
                    let x = domain[0] as f64
                        + (domain[1] as f64 - domain[0] as f64) * column as f64 / steps_x as f64;
                    inputs.push(x as f32);
                    inputs.push(y as f32);
                }
            }
            match functions[0].eval_inputs_batch(&inputs) {
                Type4BatchOutcome::Values(values) if values.len() == width * height * outputs => {
                    batch_components = Some(values);
                    batch_outputs = outputs;
                }
                Type4BatchOutcome::Interrupted => return None,
                _ => {}
            }
        }
    }
    let mut sample_index = 0usize;
    // Row 0 is the domain's y minimum; DrawOp::Shading::flip_y places it at
    // the page bottom exactly when the final domain -> page y scale is
    // positive (see sampled_flip_y).
    for row in 0..height {
        let y =
            domain[2] as f64 + (domain[3] as f64 - domain[2] as f64) * row as f64 / steps_y as f64;
        for column in 0..width {
            if sample_index != 0 && sample_index & 63 == 0 && crate::type4_budget_exhausted() {
                return None;
            }
            let x = domain[0] as f64
                + (domain[1] as f64 - domain[0] as f64) * column as f64 / steps_x as f64;
            let components = if let Some(batch) = batch_components.as_ref() {
                let start = sample_index * batch_outputs;
                batch[start..start + batch_outputs].to_vec()
            } else if functions.len() == 1 {
                functions[0].eval_inputs(&[x as f32, y as f32])
            } else {
                let mut components = Vec::new();
                for function in &functions {
                    components.extend(function.eval_inputs(&[x as f32, y as f32]));
                }
                components
            };
            if crate::type4_budget_exhausted() {
                return None;
            }
            sample_index += 1;
            let color = color_space.to_rgba(&components);
            pixels.extend_from_slice(&[
                (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                255,
            ]);
            if let Some(cmyk_pixels) = cmyk_pixels.as_mut() {
                if let Some(tint) = cmyk_tint(&components) {
                    for value in tint {
                        cmyk_pixels.push((value * 255.0).round().clamp(0.0, 255.0) as u8);
                    }
                }
            }
            if source_ok {
                match color_space.profile_components(&components) {
                    Some(source) => {
                        if let Some(buffer) = source_pixels.as_mut() {
                            for value in source {
                                buffer.push((value.clamp(0.0, 1.0) * 255.0).round() as u8);
                            }
                        }
                    }
                    None => source_ok = false,
                }
            }
        }
    }
    if !source_ok {
        source_pixels = None;
    }
    if cmyk_pixels
        .as_ref()
        .is_some_and(|pixels| pixels.len() != width * height * 4)
    {
        cmyk_pixels = None;
    }
    let background_components = dict
        .get_opt(b"Background")
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>()
        });
    let background = background_components
        .as_ref()
        .map(|components| color_space.to_rgba(components));
    let cmyk_background = background_components
        .as_ref()
        .filter(|_| cmyk)
        .and_then(|components| cmyk_tint(components));
    let source = match policy_profile {
        Some(profile) => {
            let source_background = match background_components.as_ref() {
                Some(components) => color_space.profile_components(components),
                None => None,
            };
            // A background that cannot be resolved into the same space would
            // be lost by a paint-time re-conversion; keep the baked samples.
            if background_components.is_some() && source_background.is_none() {
                None
            } else {
                Some(ShadingSource {
                    profile,
                    stops: Arc::new(Vec::new()),
                    background: source_background,
                    pixels: source_pixels.map(Arc::new),
                })
            }
        }
        None => None,
    };
    Some(ShadingData {
        // The domain -> shading-space /Matrix stays on the op so the caller can
        // order the pixmap rows by the sign of the final y scale.
        matrix: [
            matrix.a as f32,
            matrix.b as f32,
            matrix.c as f32,
            matrix.d as f32,
            matrix.e as f32,
            matrix.f as f32,
        ],
        kind: ShadingKind::Sampled {
            bounds,
            clip,
            background,
            width: width as u32,
            height: height as u32,
            bottom_up: true,
            pixels: Arc::new(pixels),
        },
        stops: Vec::new(),
        extend: [false, false],
        background: None,
        bbox: None,
        cmyk_stops: None,
        cmyk_background,
        cmyk_pixels: cmyk_pixels.map(Arc::new),
        source,
        icc: color_space.profile(),
    })
}

pub(crate) fn parse_function(doc: &Document, object: &Object) -> Option<ShadingFunction> {
    let (_, object) = doc.dereference(object).ok()?;
    let (dict, function_stream) = match object {
        Object::Dictionary(dict) => (dict, None),
        Object::Stream(stream) => (&stream.dict, Some(stream)),
        _ => return None,
    };
    match dict.get(b"FunctionType").and_then(Object::as_i64).ok()? {
        0 => {
            // Sampled function (ISO 32000-1 7.10.4): an n-bit lattice in a
            // stream, decoded per component through /Decode and clamped to
            // /Range.  Only a single-input lattice is supported here; the
            // shading callers are the only consumers and their functions are
            // 1-input (a multi-input /Size fails the parse into the damaged
            // path, like pdfium's CPDF_SampledFunction dimension check).
            let stream = function_stream?;
            let samples = parse_sampled_function(doc, dict, stream)?;
            let domain = numeric_array(doc, dict.get_opt(b"Domain")?)
                .filter(|values| values.len() >= 2)
                .map(|values| [values[0], values[1]])
                .unwrap_or([0.0, 1.0]);
            Some(ShadingFunction::Sampled { samples, domain })
        }
        2 => {
            let c0 = components(doc, dict.get_opt(b"C0"));
            let c1 = components(doc, dict.get_opt(b"C1"));
            let n = dict
                .get_deref(b"N", doc)
                .and_then(Object::as_float)
                .unwrap_or(1.0);
            Some(ShadingFunction::Exponential { c0, c1, n })
        }
        3 => {
            let functions = dict
                .get_deref(b"Functions", doc)
                .and_then(Object::as_array)
                .ok()?
                .iter()
                .filter_map(|function| parse_function(doc, function))
                .collect::<Vec<_>>();
            let bounds = numeric_array(doc, dict.get_opt(b"Bounds")?)?;
            let encode = numeric_array(doc, dict.get_opt(b"Encode")?).unwrap_or_default();
            Some(ShadingFunction::Stitching {
                functions,
                bounds,
                encode,
            })
        }
        4 => {
            let stream = function_stream?;
            let source = String::from_utf8_lossy(&stream.get_plain_content().ok()?).into_owned();
            let program = parse_postscript(&source);
            let inputs = numeric_array(doc, dict.get_opt(b"Domain")?)
                .map(|values| (values.len() / 2).max(1))
                .unwrap_or(1);
            let range = numeric_array(doc, dict.get_opt(b"Range")?)?;
            Some(ShadingFunction::Type4 {
                program,
                inputs,
                outputs: range.len() / 2,
                source,
                compiled_vm: Arc::new(std::sync::OnceLock::new()),
            })
        }
        _ => None,
    }
}

/// FunctionType 0 lattice: decode every sample through /Decode and clamp it
/// to /Range up front, so evaluation is a plain linear interpolation
/// (pdfium's CPDF_SampledFunction::Call precomputes the same tables).
pub(crate) fn parse_sampled_function(
    doc: &Document,
    dict: &torcular_syntax::Dictionary,
    stream: &torcular_syntax::lopdf::Stream,
) -> Option<Arc<Vec<Vec<f32>>>> {
    let size = numeric_array(doc, dict.get_opt(b"Size")?)?;
    if size.len() != 1 {
        return None;
    }
    let count = size[0];
    // pdfium only requires a positive integer /Size (cpdf_sampledfunc.cpp);
    // the decoded sample bytes must fit the stream, which bounds the lattice.
    if count < 1.0 || count.fract() != 0.0 || !count.is_finite() {
        return None;
    }
    let count = count as usize;
    let bits = dict
        .get_deref(b"BitsPerSample", doc)
        .and_then(Object::as_i64)
        .ok()?;
    if !matches!(bits, 1 | 2 | 4 | 8 | 12 | 16 | 24 | 32) {
        return None;
    }
    let bits = bits as u32;
    let range = numeric_array(doc, dict.get_opt(b"Range")?)?;
    if range.len() < 2 || range.len() % 2 != 0 {
        return None;
    }
    let components = range.len() / 2;
    // /Decode defaults to /Range when absent (ISO 32000-1 7.10.4, table 58).
    let decode = match dict.get(b"Decode") {
        Ok(object) => numeric_array(doc, object)?,
        Err(_) => range.clone(),
    };
    if decode.len() != range.len() {
        return None;
    }
    let data = stream.get_plain_content().ok()?;
    // One 1-D row of `count` samples; each row is byte-aligned
    // (ISO 32000-1 7.10.4 pads samples to the end of the row).
    let bytes_per_row = (count * components * bits as usize).div_ceil(8);
    if data.len() < bytes_per_row {
        return None;
    }
    let max_value = (1u64 << bits) - 1;
    let mut cursor = 0usize; // bit position of the next field start
    let mut samples = Vec::with_capacity(count);
    let mut point = Vec::with_capacity(components);
    for _ in 0..count {
        point.clear();
        for component in 0..components {
            let raw = read_bits(&data, &mut cursor, bits)?;
            let normalised = raw as f32 / max_value as f32;
            let value = decode[component * 2]
                + (decode[component * 2 + 1] - decode[component * 2]) * normalised;
            point.push(value.clamp(range[component * 2], range[component * 2 + 1]));
        }
        samples.push(point.clone());
    }
    Some(Arc::new(samples))
}

/// MSB-first bit read at an arbitrary bit offset; samples pack continuously
/// with no byte alignment between fields (a 12-bit sample may start mid-byte).
pub(crate) fn read_bits(data: &[u8], cursor: &mut usize, bits: u32) -> Option<u64> {
    let bits = bits as usize;
    if bits == 0 {
        return Some(0);
    }
    if *cursor + bits > data.len() * 8 {
        return None;
    }
    let mut value = 0u64;
    for _ in 0..bits {
        let byte = data[*cursor / 8];
        let bit = 7 - (*cursor % 8);
        value = (value << 1) | u64::from((byte >> bit) & 1);
        *cursor += 1;
    }
    Some(value)
}

pub(crate) fn components(doc: &Document, object: Option<&Object>) -> Vec<f32> {
    object
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn numeric_array(doc: &Document, object: &Object) -> Option<Vec<f32>> {
    let (_, object) = doc.dereference(object).ok()?;
    Some(
        object
            .as_array()
            .ok()?
            .iter()
            .filter_map(|object| {
                doc.dereference(object)
                    .ok()
                    .and_then(|(_, object)| object.as_float().ok())
            })
            .collect(),
    )
}

pub(crate) fn with_alpha(color: [f32; 4], alpha: f32) -> [f32; 4] {
    [
        color[0],
        color[1],
        color[2],
        color[3] * alpha.clamp(0.0, 1.0),
    ]
}

/// The first catalog output intent's ICC profile, when it has one.
///
/// Acrobat uses an output intent as the definition of DeviceCMYK/Gray values
/// that have no other default; ISO 32000-1 14.11.5 describes the intended
/// output condition, which is exactly that definition (unlike pdfium, which
/// ignores the entry).
pub(crate) fn output_intent_profile(doc: &Document) -> Option<Arc<IccProfile>> {
    let root = doc.trailer.get_opt(b"Root")?;
    let (_, catalog) = doc.dereference(root).ok()?;
    let catalog = catalog.as_dict().ok()?;
    let intents = catalog
        .get_deref(b"OutputIntents", doc)
        .ok()?
        .as_array()
        .ok()?;
    let (_, intent) = doc.dereference(intents.first()?).ok()?;
    let dict = intent.as_dict().ok()?;
    let profile = dict.get_deref(b"DestOutputProfile", doc).ok()?;
    let data = profile.as_stream().ok()?.get_plain_content().ok()?;
    IccProfile::parse(&data).map(Arc::new)
}

/// The component count of a Device* colour space name, including the inline
/// abbreviations the vendored reader accepts.
pub(crate) fn inline_device_components(name: &[u8]) -> Option<usize> {
    match name {
        b"DeviceGray" | b"G" | b"Gray" => Some(1),
        b"DeviceRGB" | b"RGB" => Some(3),
        b"DeviceCMYK" | b"CMYK" => Some(4),
        b"DeviceRGBA" | b"RGBA" => Some(4),
        _ => None,
    }
}

/// The resolved `/Separation` or `/DeviceN` colour space of an image, when
/// it has more than one tint component.  `color_space_override` carries the
/// array that a named `/ColorSpace` resource entry stood for.
pub(crate) fn multi_component_device_n_space(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    color_space_override: Option<&Object>,
    defaults: &DefaultColorSpaces,
) -> Option<PdfColorSpace> {
    let object = color_space_override.or_else(|| stream.dict.get_deref(b"ColorSpace", doc).ok())?;
    let kind = match object {
        Object::Name(name) => Some(name.as_slice()),
        Object::Array(array) => array.first().and_then(|first| first.as_name().ok()),
        _ => None,
    };
    if !matches!(kind, Some(b"Separation" | b"DeviceN")) {
        return None;
    }
    let space = parse_color_space_with_defaults(doc, object, defaults)?;
    (space.components() > 1).then_some(space)
}

/// One sample's value after `/Decode`, mirroring the renderer's
/// `decoded_fraction` (ISO 32000-1 Table 89).
pub(crate) fn decoded_component(
    decode: Option<&[f32]>,
    component: usize,
    sample: u32,
    maximum: u32,
) -> f32 {
    let (minimum, maximum_value) = decode
        .and_then(|decode| {
            (decode.len() >= component * 2 + 2)
                .then(|| (decode[component * 2], decode[component * 2 + 1]))
        })
        .unwrap_or((0.0, 1.0));
    let raw = if maximum == 0 {
        0.0
    } else {
        sample as f32 / maximum as f32
    };
    (minimum + raw * (maximum_value - minimum)).clamp(0.0, 1.0)
}

/// Folds a raw multi-component `/Separation`/`/DeviceN` image through its
/// tint transform into an 8-bit RGB image.
///
/// DeviceN tints are per-component values, but a parsed [ImageData] stores
/// one byte per pixel (an index or a single tint) that the renderer expands
/// with its palette path.  Rewriting the samples here keeps that model: after
/// this the image is plain `/DeviceRGB`, with `/Decode` already applied so
/// the renderer must not apply it again.  The tint transform is evaluated
/// with rendering intent 0 and BPC off, which is what pdf.js does when it
/// bakes an image's colour into its sample data (PDFImage.createImageData
/// calls getRgbItem with the parser's default intent).
pub(crate) fn convert_device_n_image(
    image: &mut ImageData,
    space: &PdfColorSpace,
) -> Result<(), String> {
    let components = space.components();
    debug_assert!(components > 1);
    let bits = image.bits_per_component;
    if !matches!(bits, 1 | 2 | 4 | 8 | 16) {
        return Err(format!(
            "{components}-component DeviceN image at {bits} bits per component is not tint-converted"
        ));
    }
    if !matches!(image.filter, ImageFilter::Raw) {
        return Err(format!(
            "{components}-component DeviceN image with {:?} samples is not tint-converted",
            image.filter
        ));
    }
    let width = image.width as usize;
    let height = image.height as usize;
    let row_bits = width
        .checked_mul(components)
        .and_then(|value| value.checked_mul(bits as usize))
        .ok_or_else(|| "DeviceN image dimensions overflow".to_string())?;
    let row_bytes = row_bits.div_ceil(8);
    let needed = row_bytes
        .checked_mul(height)
        .ok_or_else(|| "DeviceN image dimensions overflow".to_string())?;
    if image.data.len() < needed {
        return Err(format!(
            "{components}-component DeviceN image has {} sample bytes, expected {needed}",
            image.data.len()
        ));
    }
    let maximum = (1u32 << bits) - 1;
    let mask_ranges = if image.smask.is_none() {
        image
            .mask_ranges
            .as_deref()
            .filter(|ranges| ranges.len() >= components * 2)
    } else {
        None
    };
    let mut mask_alpha = mask_ranges.map(|_| Vec::with_capacity(width * height));
    let decode = image.decode.as_ref().map(|decode| decode.as_slice());
    let mut rgba = Vec::with_capacity(width * height * 3);
    let mut samples = Vec::with_capacity(components);
    for y in 0..height {
        let row = &image.data[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..width {
            samples.clear();
            let mut masked = mask_ranges.is_some();
            for component in 0..components {
                let sample =
                    device_n_sample(row, (x * components + component) * bits as usize, bits);
                if let Some(ranges) = mask_ranges {
                    let value = i64::from(sample);
                    let low = ranges[component * 2].clamp(0, i64::from(maximum));
                    let high = ranges[component * 2 + 1].clamp(0, i64::from(maximum));
                    if value < low || value > high {
                        masked = false;
                    }
                }
                samples.push(decoded_component(decode, component, sample, maximum));
            }
            if let Some(alpha) = mask_alpha.as_mut() {
                alpha.push(if masked { 0 } else { 255 });
            }
            let rgb = space.to_rgba(&samples);
            rgba.extend_from_slice(&[
                (rgb[0] * 255.0).round().clamp(0.0, 255.0) as u8,
                (rgb[1] * 255.0).round().clamp(0.0, 255.0) as u8,
                (rgb[2] * 255.0).round().clamp(0.0, 255.0) as u8,
            ]);
        }
    }
    image.data = Arc::new(rgba);
    image.color_space = ImageColorSpace::Rgb;
    image.bits_per_component = 8;
    image.palette = None;
    image.cmyk_palette = None;
    image.cmyk_palette_icc = None;
    image.icc = None;
    image.lab = false;
    image.decode = None;
    image.mask_ranges = None;
    if let Some(alpha) = mask_alpha {
        image.smask = Some(Arc::new(ImageData {
            lab: false,
            width: image.width,
            height: image.height,
            bits_per_component: 8,
            color_space: ImageColorSpace::Gray,
            filter: ImageFilter::Raw,
            data: Arc::new(alpha),
            palette: None,
            cmyk_palette: None,
            cmyk_palette_icc: None,
            palette_icc: None,
            palette_src: None,
            mask_ranges: None,
            decode: None,
            image_mask: false,
            smask: None,
            mask_image: None,
            matte: None,
            icc: None,
            interpolate: false,
        }));
    }
    Ok(())
}

fn device_n_sample(row: &[u8], bit_offset: usize, bits: u8) -> u32 {
    match bits {
        8 => u32::from(row[bit_offset / 8]),
        16 => {
            let index = bit_offset / 8;
            (u32::from(row[index]) << 8) | u32::from(row[index + 1])
        }
        _ => {
            let byte = row[bit_offset / 8];
            let shift = 8 - bits as usize - (bit_offset % 8);
            let mask = ((1u16 << bits) - 1) as u8;
            u32::from((byte >> shift) & mask)
        }
    }
}

pub(crate) fn image_data(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    defaults: &DefaultColorSpaces,
    color_space_override: Option<&Object>,
) -> Option<ImageData> {
    image_data_depth(doc, stream, defaults, color_space_override, 0)
}

pub(crate) fn jbig2_globals(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
) -> Option<Arc<Vec<u8>>> {
    let parms = stream.dict.get_deref(b"DecodeParms", doc).ok()?;
    let dict = match parms {
        Object::Dictionary(dict) => dict,
        Object::Array(array) => array.iter().find_map(|object| {
            let (_, object) = doc.dereference(object).ok()?;
            let dict = object.as_dict().ok()?;
            dict.get_opt(b"JBIG2Globals")?;
            Some(dict)
        })?,
        _ => return None,
    };
    let globals = dict.get_deref(b"JBIG2Globals", doc).ok()?;
    let globals = globals.as_stream().ok()?;
    globals.decompressed_content().ok().map(Arc::new)
}

/// Reads the `CCITTFaxDecode` parameters (ISO 32000-1 7.4.6, Table 11).
///
/// The array form of `/DecodeParms` lines the entries up with `/Filter`, so
/// the fax dictionary is at the position of `CCITTFaxDecode`; the entries
/// for the parameterless filters in front of it are `null`.  A dictionary
/// form applies to a stream with a single decoder.
pub(crate) fn ccitt_params(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
) -> (i16, u16, bool) {
    let parms = stream.dict.get_deref(b"DecodeParms", doc).ok();
    let dict = match parms {
        Some(Object::Dictionary(dict)) => Some(dict.clone()),
        Some(Object::Array(array)) => stream.filters().ok().and_then(|filters| {
            let index = filters.iter().position(|name| *name == b"CCITTFaxDecode")?;
            let (_, object) = doc.dereference(array.get(index)?).ok()?;
            object.as_dict().ok().cloned()
        }),
        _ => None,
    };
    let Some(dict) = dict else {
        return (0, 0, false);
    };
    let number = |key: &[u8]| {
        dict.get_deref(key, doc)
            .ok()
            .and_then(|object| object.as_i64().ok())
    };
    (
        number(b"K").unwrap_or(0).clamp(-32768, 32767) as i16,
        number(b"Columns").unwrap_or(0).clamp(0, 65535) as u16,
        dict.get_deref(b"BlackIs1", doc)
            .ok()
            .and_then(|object| object.as_bool().ok())
            .unwrap_or(false),
    )
}

/// The `/N` component count of an `/ICCBased` colour-space array's profile
/// stream (ISO 32000-1 Table 67: 1 grey, 3 RGB, 4 CMYK).
pub(crate) fn icc_based_components(doc: &Document, array: &[Object]) -> Option<i64> {
    let stream = dereference_stream(doc, array.get(1)?)?;
    stream.dict.get(b"N").and_then(Object::as_i64).ok()
}

/// Parses an `/ICCBased` colour-space array into its profile.  `None` for a
/// different space, an unreadable stream or an unsupported channel count.
thread_local! {
    /// A small bounded memo of parsed ICC profiles, keyed by a 128-bit digest
    /// of the profile bytes and its /N.  A page that repeats one profile (a
    /// default space on every image, the same /ICCBased entry on fills and
    /// shadings) otherwise re-parses the LUT for every use.
    static ICC_MEMO: std::cell::RefCell<Vec<((u64, u64), Arc<IccProfile>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Weak store for image sample buffers.  Pages of one document re-read the
    /// same image XObject into fresh `Arc<Vec<u8>>`s; the renderer's decoded
    /// image cache keys on the buffer address, so sharing the `Arc` across
    /// pages turns a re-decode into a cache hit and counts the bytes once.
    static IMAGE_DATA_MEMO:
        std::cell::RefCell<FxHashMap<(u64, u64), Vec<std::sync::Weak<Vec<u8>>>>> =
        std::cell::RefCell::new(FxHashMap::default());
}

fn image_data_key(data: &[u8]) -> (u64, u64) {
    const PRIME1: u64 = 0x0000_0100_0000_01b3;
    const PRIME2: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut first = 0xcbf2_9ce4_8422_2325u64;
    let mut second = 0x9e37_79b9_7f4a_7c15u64;
    let mut mix_block = |block: &[u8]| {
        let (words, rest) = block.as_chunks::<8>();
        for word in words {
            let value = u64::from_ne_bytes(*word);
            first = (first ^ value).wrapping_mul(PRIME1);
            second = (second.rotate_left(13) ^ value).wrapping_mul(PRIME2);
        }
        for &byte in rest {
            let value = u64::from(byte);
            first = (first ^ value).wrapping_mul(PRIME1);
            second = (second.rotate_left(7) ^ value).wrapping_mul(PRIME2);
        }
    };
    if data.len() <= 8192 {
        mix_block(data);
    } else {
        mix_block(&data[..4096]);
        mix_block(&data[data.len() - 4096..]);
    }
    let length = data.len() as u64;
    first = (first ^ length).wrapping_mul(PRIME1);
    second = (second.rotate_left(17) ^ length).wrapping_mul(PRIME2);
    (first, second)
}

fn intern_image_data(data: Vec<u8>) -> Arc<Vec<u8>> {
    if data.is_empty() {
        return Arc::new(data);
    }
    let key = image_data_key(&data);
    if let Some(existing) = IMAGE_DATA_MEMO.with(|memo| {
        memo.borrow().get(&key).and_then(|entries| {
            entries.iter().find_map(|weak| {
                let arc = weak.upgrade()?;
                (*arc == data).then_some(arc)
            })
        })
    }) {
        return existing;
    }
    let arc = Arc::new(data);
    IMAGE_DATA_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        // Only pay for dead-entry pruning when the map is actually full: a
        // page with thousands of unique images hits this path once per clear,
        // not on every insert.  16384 entries cover the largest image-dense
        // page seen in the corpus without dropping live weak handles.
        if memo.len() >= 16384 {
            for entries in memo.values_mut() {
                entries.retain(|weak| weak.strong_count() > 0);
            }
            memo.retain(|_, entries| !entries.is_empty());
            if memo.len() >= 16384 {
                memo.clear();
            }
        }
        memo.entry(key).or_default().push(Arc::downgrade(&arc));
    });
    arc
}

pub(crate) fn icc_profile_key(data: &[u8], components: i64) -> (u64, u64) {
    let mut first = 0xcbf2_9ce4_8422_2325u64;
    let mut second = 0x9e37_79b9_7f4a_7c15u64;
    for byte in data {
        let value = u64::from(*byte);
        first = (first ^ value).wrapping_mul(0x0000_0100_0000_01b3);
        second = (second.rotate_left(7) ^ value).wrapping_mul(0x0000_0100_0000_01b3);
    }
    (first ^ components as u64, second)
}

pub(crate) fn icc_memo_lookup(key: (u64, u64)) -> Option<Arc<IccProfile>> {
    ICC_MEMO.with(|memo| {
        let memo = memo.borrow();
        memo.iter()
            .find(|(cached, _)| *cached == key)
            .map(|(_, profile)| Arc::clone(profile))
    })
}

pub(crate) fn icc_memo_store(key: (u64, u64), profile: Arc<IccProfile>) {
    const LIMIT: usize = 16;
    ICC_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if memo.iter().any(|(cached, _)| *cached == key) {
            return;
        }
        if memo.len() >= LIMIT {
            memo.remove(0);
        }
        memo.push((key, profile));
    });
}

pub(crate) fn icc_profile(doc: &Document, space: &Object) -> Option<Arc<IccProfile>> {
    let array = space.as_array().ok()?;
    if array.first().and_then(|object| object.as_name().ok()) != Some(b"ICCBased") {
        return None;
    }
    let stream = dereference_stream(doc, array.get(1)?)?;
    let components = stream.dict.get(b"N").and_then(Object::as_i64).ok()?;
    let data = stream.get_plain_content().ok()?;
    let key = icc_profile_key(&data, components);
    if let Some(profile) = icc_memo_lookup(key) {
        return Some(profile);
    }
    let profile = match components {
        1 => torcular_display::icc::GrayTransform::parse(&data)
            .map(|transform| Arc::new(IccProfile::Gray(transform))),
        3 => {
            // lcms prefers a LUT over the matrix/TRC shaper when both exist.
            if let Some(lut) = torcular_display::cmyk_icc::RgbLutTransform::parse(&data) {
                if lut.has_forward() {
                    return Some(Arc::new(IccProfile::Rgb(
                        torcular_display::RgbProfile::Lut(lut),
                    )));
                }
            }
            torcular_display::icc::IccTransform::parse(&data).map(|transform| {
                Arc::new(IccProfile::Rgb(torcular_display::RgbProfile::Matrix(
                    transform,
                )))
            })
        }
        4 => torcular_display::cmyk_icc::CmykIccTransform::parse(&data)
            .map(|transform| Arc::new(IccProfile::Cmyk(transform))),
        _ => None,
    }?;
    icc_memo_store(key, Arc::clone(&profile));
    Some(profile)
}

pub(crate) fn image_data_depth(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    defaults: &DefaultColorSpaces,
    color_space_override: Option<&Object>,
    depth: usize,
) -> Option<ImageData> {
    if depth > 4 {
        return None;
    }
    let width = stream
        .dict
        .get_deref(b"Width", doc)
        .and_then(Object::as_i64)
        .ok()?;
    let height = stream
        .dict
        .get_deref(b"Height", doc)
        .and_then(Object::as_i64)
        .ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }

    let image_mask = stream
        .dict
        .get_deref(b"ImageMask", doc)
        .ok()
        .and_then(|object| object.as_bool().ok())
        .unwrap_or(false);
    let color_object =
        color_space_override.or_else(|| stream.dict.get_deref(b"ColorSpace", doc).ok());
    let color_name = color_object.and_then(|object| match object {
        Object::Name(name) => Some(name.clone()),
        Object::Array(array) => array
            .first()
            .and_then(|first| first.as_name().ok())
            .map(PdfName::from),
        _ => None,
    });
    // Raw Lab samples are not RGB: the display list carries the flag so the
    // renderer converts after the codec (Indexed Lab palettes are already
    // converted below and stay RGB).
    let mut is_lab = color_name.as_deref() == Some(b"Lab");
    // A /DefaultRGB that names Lab makes DeviceRGB samples Lab components.
    if !is_lab
        && color_name.as_deref() == Some(b"DeviceRGB")
        && matches!(defaults.rgb(), PdfColorSpace::Lab)
    {
        is_lab = true;
    }
    let mut palette = None;
    let mut cmyk_palette = None;
    let mut cmyk_palette_icc: Option<Arc<IccProfile>> = None;
    let mut palette_icc: Option<Arc<IccProfile>> = None;
    let mut palette_src: Option<Arc<Vec<[u8; 4]>>> = None;
    let mut color_space = if image_mask {
        ImageColorSpace::Gray
    } else if color_name.as_deref() == Some(b"Indexed") {
        let array = color_object.and_then(|object| object.as_array().ok())?;
        // The base may be a name or a full colour-space array (/ICCBased,
        // /Separation, ...); a Device* base resolves through this scope's
        // defaults like any other occurrence (ISO 32000-1 8.6.5.6).
        let base_space = array
            .get(1)
            .and_then(|object| parse_color_space_with_defaults(doc, object, defaults));
        let base_components = base_space
            .as_ref()
            .map(PdfColorSpace::components)
            .or_else(|| {
                array
                    .get(1)
                    .and_then(|object| object.as_name().ok())
                    .map(|name| {
                        if name == b"DeviceGray" {
                            1
                        } else if name == b"DeviceCMYK" {
                            4
                        } else {
                            3
                        }
                    })
            })
            .unwrap_or(3);
        let high = array
            .get(2)
            .and_then(|object| object.as_i64().ok())
            .unwrap_or(0)
            .clamp(0, 65535) as usize;
        let lookup_object = array
            .get(3)
            .and_then(|object| doc.dereference(object).ok())
            .map(|(_, object)| object);
        let lookup_storage;
        let lookup: Option<&[u8]> = match lookup_object {
            Some(Object::String(data, _)) => Some(data.as_slice()),
            Some(Object::Stream(stream)) => {
                lookup_storage = stream.get_plain_content().ok()?;
                Some(lookup_storage.as_slice())
            }
            _ => None,
        };
        if let Some(lookup) = lookup {
            let entries = (high + 1).min(lookup.len() / base_components);
            // An ICC base space (RGB or a Separation/DeviceN/Indexed
            // alternate) converts the palette differently per intent/BPC, so
            // keep the source components for a paint-time re-conversion.
            let policy_profile = base_space.as_ref().and_then(|base| base.policy_profile());
            let mut source_ok = policy_profile.is_some();
            let mut source_entries = policy_profile.as_ref().map(|_| Vec::with_capacity(entries));
            let mut colors = Vec::with_capacity(entries);
            if matches!(base_space, Some(PdfColorSpace::Rgb { icc: None })) {
                for index in 0..entries {
                    let offset = index * 3;
                    colors.push([lookup[offset], lookup[offset + 1], lookup[offset + 2]]);
                }
            } else if matches!(base_space, Some(PdfColorSpace::Gray { icc: None })) {
                for &value in lookup.iter().take(entries) {
                    colors.push([value, value, value]);
                }
            } else {
                for index in 0..entries {
                    let offset = index * base_components;
                    // Palette bytes are sample values in the base space, so a
                    // Lab palette needs its L/a/b ranges (ISO 32000-1 Table 89)
                    // and a CalRGB palette its parametric transform.  Raw bytes
                    // are correct only for DeviceRGB.
                    let color = match &base_space {
                        Some(base) => {
                            let components = (0..base_components)
                                .map(|component| {
                                    let (low, high) = base.decode_range(component);
                                    low + (high - low)
                                        * (f32::from(lookup[offset + component]) / 255.0)
                                })
                                .collect::<Vec<_>>();
                            if source_ok {
                                match base.profile_components(&components) {
                                    Some(source) => {
                                        if let Some(entries) = source_entries.as_mut() {
                                            let mut entry = [0u8; 4];
                                            for (slot, value) in entry.iter_mut().zip(source.iter())
                                            {
                                                *slot =
                                                    (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                                            }
                                            entries.push(entry);
                                        }
                                    }
                                    None => source_ok = false,
                                }
                            }
                            let rgba = base.to_rgba(&components);
                            [
                                (rgba[0] * 255.0).round().clamp(0.0, 255.0) as u8,
                                (rgba[1] * 255.0).round().clamp(0.0, 255.0) as u8,
                                (rgba[2] * 255.0).round().clamp(0.0, 255.0) as u8,
                            ]
                        }
                        None => [lookup[offset], lookup[offset + 1], lookup[offset + 2]],
                    };
                    colors.push(color);
                }
            }
            palette = Some(Arc::new(colors));
            // A CMYK base keeps its existing per-pass treatment
            // (`cmyk_palette_icc`); the RGB/gray base re-converts here.
            if let Some(profile) = policy_profile {
                if !matches!(profile.as_ref(), IccProfile::Cmyk(_)) {
                    palette_icc = Some(profile);
                    if source_ok {
                        palette_src = source_entries.map(Arc::new);
                    }
                }
            }
            if base_components == 4 {
                if let Some(base) = base_space.as_ref() {
                    let mut cmyk = Vec::with_capacity(entries);
                    for index in 0..entries {
                        let offset = index * base_components;
                        let mut tint = [0u8; 4];
                        for (channel, value) in tint.iter_mut().enumerate() {
                            let (low, high) = base.decode_range(channel);
                            let sample = f32::from(lookup[offset + channel]) / 255.0;
                            *value = ((low + (high - low) * sample) * 255.0)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                        }
                        cmyk.push(tint);
                    }
                    cmyk_palette = Some(Arc::new(cmyk));
                    if let Some(base) = base_space.as_ref() {
                        cmyk_palette_icc = base.profile();
                    }
                }
            }
        }
        ImageColorSpace::Indexed
    } else if matches!(color_name.as_deref(), Some(b"Separation"))
        || matches!(color_name.as_deref(), Some(b"DeviceN"))
    {
        // A Separation (or single-component DeviceN) image stores one tint
        // sample per pixel; the colour comes from the tint transform and its
        // alternate space.  Fold the whole 0..1 range into a 256-entry
        // palette so the renderer's Indexed path applies it unchanged.
        match color_object.and_then(|object| parse_color_space_with_defaults(doc, object, defaults))
        {
            Some(space) if space.components() == 1 => {
                // The baked entries use intent 0 with BPC off; an ICC RGB
                // alternate keeps the transformed device components so the
                // renderer can re-convert the ramp under the paint-time
                // intent (the same hook an /Indexed ICC palette uses).
                let policy_profile = space.policy_profile();
                let mut source_ok = policy_profile.is_some();
                let mut colors = Vec::with_capacity(256);
                let mut source_entries = Vec::with_capacity(256);
                for index in 0..256usize {
                    let tint = index as f32 / 255.0;
                    let rgba = space.to_rgba(&[tint]);
                    colors.push([
                        (rgba[0] * 255.0).round().clamp(0.0, 255.0) as u8,
                        (rgba[1] * 255.0).round().clamp(0.0, 255.0) as u8,
                        (rgba[2] * 255.0).round().clamp(0.0, 255.0) as u8,
                    ]);
                    if source_ok {
                        match space.profile_components(&[tint]) {
                            Some(source) => {
                                let mut entry = [0u8; 4];
                                for (slot, value) in entry.iter_mut().zip(source.iter()) {
                                    *slot = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                                }
                                source_entries.push(entry);
                            }
                            None => source_ok = false,
                        }
                    }
                }
                palette = Some(Arc::new(colors));
                if let Some(profile) = policy_profile {
                    if matches!(profile.as_ref(), IccProfile::Cmyk(_)) {
                        // A CMYK alternate drives the ink passes, not the RGB
                        // re-conversion: each tint transform result is already
                        // the alternate's four device components in 0..1, so
                        // they form the cmyk_palette the indexed ink decoder
                        // complements per pass.  The baked RGB palette above
                        // stays as the no-ink fallback.
                        if source_ok {
                            cmyk_palette = Some(Arc::new(source_entries));
                            cmyk_palette_icc = Some(profile);
                        }
                    } else {
                        palette_icc = Some(profile);
                        if source_ok {
                            palette_src = Some(Arc::new(source_entries));
                        }
                    }
                }
                ImageColorSpace::Indexed
            }
            _ => ImageColorSpace::Rgb,
        }
    } else if color_name.as_deref() == Some(b"ICCBased") {
        // The profile's /N selects the device space, so a four-channel
        // profile decodes through the CMYK path rather than as RGB.
        match color_object
            .and_then(|object| object.as_array().ok())
            .and_then(|array| icc_based_components(doc, array))
        {
            Some(1) => ImageColorSpace::Gray,
            Some(4) => ImageColorSpace::Cmyk,
            _ => ImageColorSpace::Rgb,
        }
    } else {
        color_name
            .as_deref()
            .map(|name| {
                if name == b"DeviceGray" {
                    ImageColorSpace::Gray
                } else if name == b"DeviceCMYK" {
                    ImageColorSpace::Cmyk
                } else {
                    ImageColorSpace::Rgb
                }
            })
            .unwrap_or(ImageColorSpace::Rgb)
    };

    let bits_per_component = if image_mask {
        1
    } else {
        stream
            .dict
            .get_deref(b"BitsPerComponent", doc)
            .and_then(Object::as_i64)
            .unwrap_or(8)
            .clamp(1, 16) as u8
    };

    let filters = stream.filters().unwrap_or_default();
    let filter = if filters.iter().any(|name| *name == b"JBIG2Decode") {
        ImageFilter::Jbig2 {
            globals: jbig2_globals(doc, stream),
        }
    } else if filters.iter().any(|name| *name == b"DCTDecode") {
        ImageFilter::Dct
    } else if filters.iter().any(|name| *name == b"JPXDecode") {
        ImageFilter::Jpx
    } else if filters.iter().any(|name| *name == b"CCITTFaxDecode") {
        let (k, columns, black_is_1) = ccitt_params(doc, stream);
        ImageFilter::Ccitt {
            k,
            columns,
            black_is_1,
        }
    } else {
        ImageFilter::Raw
    };

    let has_terminal_image_filter = filters.iter().any(|filter| {
        matches!(
            *filter,
            b"DCTDecode" | b"JPXDecode" | b"JBIG2Decode" | b"CCITTFaxDecode"
        )
    });
    let data = if has_terminal_image_filter {
        stream
            .decompressed_before_image_filter()
            .unwrap_or_else(|_| stream.content.clone())
    } else {
        stream
            .decompressed_content()
            .unwrap_or_else(|_| stream.content.clone())
    };

    // A Device* name resolves through this resource scope's default space
    // (ISO 32000-1 8.6.5.6); its ICC profile converts the samples.
    let mut icc = color_object
        .and_then(|object| icc_profile(doc, object))
        .or_else(|| match color_name.as_deref() {
            Some(b"DeviceGray") => defaults.gray_profile(),
            Some(b"DeviceRGB") => defaults.rgb_profile(),
            Some(b"DeviceCMYK") => defaults.cmyk_profile(),
            _ => None,
        })
        .or_else(|| {
            // Table 89 requires /ColorSpace except for JPX; a codestream ICC
            // profile is the only colour definition such a repaired file
            // carries.  With a /ColorSpace present the PDF one wins.
            if color_object.is_none() && !image_mask {
                torcular_display::embedded_icc(&filter, &data)
            } else {
                None
            }
        });
    if icc.is_none() && !image_mask {
        // A /CalRGB space is a parametric CIE transform, not an ICC profile;
        // it rides the same hook so image decoding applies it once.
        let cal = color_object
            .and_then(|object| parse_color_space(doc, object))
            .and_then(|space| match space {
                PdfColorSpace::CalRgb { transform } => Some(transform),
                _ => None,
            })
            .or_else(|| match color_name.as_deref() {
                Some(b"DeviceRGB") => match defaults.rgb() {
                    PdfColorSpace::CalRgb { transform } => Some(transform),
                    _ => None,
                },
                _ => None,
            });
        if let Some(transform) = cal {
            icc = Some(Arc::new(IccProfile::CalRgb((*transform).clone())));
        }
    }
    if color_object.is_none() && !image_mask {
        color_space = match icc.as_deref() {
            Some(IccProfile::Gray(_)) => ImageColorSpace::Gray,
            Some(IccProfile::Cmyk(_)) => ImageColorSpace::Cmyk,
            Some(IccProfile::Rgb(_) | IccProfile::CalRgb(_)) => ImageColorSpace::Rgb,
            // A JPX codestream names its own space in the `colr` box; with
            // neither that nor an ICC profile the component count decides
            // (ISO 32000-1 Table 89 leaves /ColorSpace optional for JPX).
            None if matches!(filter, ImageFilter::Jpx) => {
                torcular_display::jpx_color_space(&data).unwrap_or(color_space)
            }
            None => color_space,
        };
    }

    let interpolate = stream
        .dict
        .get_deref(b"Interpolate", doc)
        .ok()
        .and_then(|object| object.as_bool().ok())
        .unwrap_or(false);

    let smask_stream = stream
        .dict
        .get_deref(b"SMask", doc)
        .ok()
        .and_then(|object| object.as_stream().ok());
    // A /Mask stream is a stencil XObject clipping this image (ISO
    // 32000-1 8.9.6.4); the array form carries colour ranges instead and is
    // recorded in mask_ranges below.
    let mask_stream = stream
        .dict
        .get_deref(b"Mask", doc)
        .ok()
        .and_then(|object| object.as_stream().ok());
    // `/Matte` lives in the soft-mask dictionary but is expressed in this
    // image's colour space; it tells the renderer the samples were
    // preblended with the mask alpha (ISO 32000-1 11.6.5.3).
    let matte = smask_stream
        .and_then(|smask| smask.dict.get_deref(b"Matte", doc).ok())
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            Arc::new(
                array
                    .iter()
                    .filter_map(|object| object.as_float().ok())
                    .collect::<Vec<f32>>(),
            )
        })
        .filter(|values: &Arc<Vec<f32>>| !values.is_empty());

    Some(ImageData {
        lab: is_lab,
        cmyk_palette,
        cmyk_palette_icc,
        width: width as u32,
        height: height as u32,
        bits_per_component,
        color_space,
        filter,
        data: intern_image_data(data),
        palette,
        palette_icc,
        palette_src,
        mask_ranges: stream
            .dict
            .get_deref(b"Mask", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                Arc::new(
                    array
                        .iter()
                        .filter_map(|object| match object {
                            Object::Integer(value) => Some(*value),
                            Object::Real(value) => Some(*value as i64),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .filter(|ranges: &Arc<Vec<i64>>| !ranges.is_empty()),
        image_mask,
        decode: stream
            .dict
            .get_deref(b"Decode", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                Arc::new(
                    array
                        .iter()
                        .filter_map(|object| object.as_float().ok())
                        .collect::<Vec<f32>>(),
                )
            })
            .filter(|values: &Arc<Vec<f32>>| !values.is_empty()),
        smask: smask_stream
            .and_then(|smask| image_data_depth(doc, smask, defaults, None, depth + 1))
            .map(Arc::new),
        mask_image: mask_stream
            .and_then(|mask| image_data_depth(doc, mask, defaults, None, depth + 1))
            .map(Arc::new),
        matte,
        icc,
        interpolate,
    })
}
