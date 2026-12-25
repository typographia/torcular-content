//! Transparency `/Group` parsing and BeginGroup flag encoding.

use super::*;

/// `BeginGroup` flag bits for transparency groups.  The host protocol keeps
/// these in the existing flag argument of `begin_group`, so no serialized
/// layout or version changes are needed.
pub(crate) const GROUP_FLAG_ISOLATED: u32 = 1;
pub(crate) const GROUP_FLAG_GRAY: u32 = 2;
pub(crate) const GROUP_FLAG_KNOCKOUT: u32 = 8;
pub(crate) const GROUP_FLAG_CMYK: u32 = 16;

/// Parsed `/Group << /S /Transparency ... >>` properties for a form or
/// annotation appearance.
#[derive(Clone, Debug, Default)]
pub struct PdfFormGroup {
    pub isolated: bool,
    pub knockout: bool,
    pub gray: bool,
    pub cmyk: bool,
    /// The group's `/CS` is an ICCBased four-component profile.  The VM
    /// resource model carries no ICC profile for group ink passes, so lowering
    /// rejects these pages and leaves them to the legacy interpreter.
    pub cmyk_icc: bool,
}

impl PdfFormGroup {
    /// Flags for a form's invocation group.  A knockout DeviceCMYK form is a
    /// normal knockout group, not an ink-pass group (legacy run_form).
    pub(crate) fn form_begin_flags(&self) -> u32 {
        let mut flags = 0;
        if self.isolated {
            flags |= GROUP_FLAG_ISOLATED;
            if self.gray {
                flags |= GROUP_FLAG_GRAY;
            }
        }
        if self.knockout {
            flags |= GROUP_FLAG_KNOCKOUT;
        }
        if self.cmyk && !self.knockout {
            flags |= GROUP_FLAG_CMYK;
        }
        flags
    }

    /// Flags for a page's transparency group.  The page group is always
    /// isolated and its /CS applies whatever /I says.
    pub(crate) fn page_begin_flags(&self) -> u32 {
        let mut flags = GROUP_FLAG_ISOLATED;
        if self.gray {
            flags |= GROUP_FLAG_GRAY;
        }
        if self.knockout {
            flags |= GROUP_FLAG_KNOCKOUT;
        }
        if self.cmyk {
            flags |= GROUP_FLAG_CMYK;
        }
        flags
    }
}

pub(crate) fn is_cmyk_icc_space(document: &Document, object: &Object) -> bool {
    let resolved = deref(document, object);
    let Object::Array(items) = resolved else {
        return false;
    };
    if items
        .first()
        .and_then(|item| deref(document, item).as_name().ok())
        != Some(b"ICCBased".as_slice())
    {
        return false;
    }
    let Some(stream) = items.get(1).map(|item| deref(document, item)) else {
        return false;
    };
    stream
        .as_stream()
        .ok()
        .and_then(|stream| stream.dict.get(b"N").ok())
        .and_then(|value| value.as_i64().ok())
        == Some(4)
}

fn named_cmyk_icc(document: &Document, resources: &Dictionary, name: &[u8]) -> bool {
    let Ok(spaces) = resources.get_deref(b"ColorSpace", document) else {
        return false;
    };
    let Ok(spaces) = spaces.as_dict() else {
        return false;
    };
    let Ok(entry) = spaces.get_deref(name, document) else {
        return false;
    };
    is_cmyk_icc_space(document, entry)
}

pub(crate) fn form_group(
    document: &Document,
    dict: &Dictionary,
    resources: Option<&ResourceMaps>,
) -> Option<PdfFormGroup> {
    let group = dict.get_deref(b"Group", document).ok()?;
    let group = group.as_dict().ok()?;
    let subtype = group.get_deref(b"S", document).ok()?;
    if subtype.as_name().ok() != Some(b"Transparency".as_slice()) {
        return None;
    }
    let flag = |key: &[u8]| {
        group
            .get_deref(key, document)
            .ok()
            .and_then(|object| object.as_bool().ok())
            .unwrap_or(false)
    };
    let isolated = flag(b"I");
    let knockout = flag(b"K");
    let mut cmyk_icc = false;
    let components = if isolated {
        group.get_deref(b"CS", document).ok().and_then(|space| {
            if let Ok(name) = space.as_name() {
                if resources.is_some_and(|maps| maps.cmyk_icc.contains(name)) {
                    cmyk_icc = true;
                }
                if let Some(space) = resources.and_then(|maps| maps.color_spaces.get(name)) {
                    return Some(space.components());
                }
            } else if is_cmyk_icc_space(document, &space) {
                cmyk_icc = true;
            }
            let defaults = DefaultColorSpaces::default();
            crate::interp::parse_color_space_with_defaults(document, &space, &defaults)
                .map(|space| space.components())
        })
    } else {
        None
    };
    Some(PdfFormGroup {
        isolated,
        knockout,
        gray: components == Some(1),
        cmyk: components == Some(4),
        cmyk_icc,
    })
}

pub(crate) fn page_transparency_group(
    document: &Document,
    page_id: ObjectId,
) -> Option<PdfFormGroup> {
    let page = document.get_dictionary(page_id).ok()?;
    let group = page.get_deref(b"Group", document).ok()?;
    let group = group.as_dict().ok()?;
    if group.get_deref(b"S", document).ok()?.as_name().ok()? != b"Transparency" {
        return None;
    }
    let resources = merged_page_resources(document, page_id);
    let mut defaults = DefaultColorSpaces::default();
    parse_default_color_spaces(document, &resources, &mut defaults);
    let space = group.get_deref(b"CS", document).ok()?;
    let mut cmyk_icc = is_cmyk_icc_space(document, &space);
    if let Ok(name) = space.as_name() {
        if named_cmyk_icc(document, &resources, name) {
            cmyk_icc = true;
        }
    }
    let resolved = crate::interp::parse_color_space_with_defaults(document, &space, &defaults)
        .or_else(|| {
            let name = space.as_name().ok()?;
            let color_spaces = resources.get_deref(b"ColorSpace", document).ok()?;
            let entry = color_spaces
                .as_dict()
                .ok()?
                .get_deref(name, document)
                .ok()?;
            crate::interp::parse_color_space_with_defaults(document, &entry, &defaults)
        });
    let components = resolved?.components();
    if !matches!(components, 1 | 4) {
        return None;
    }
    let knockout = group
        .get_deref(b"K", document)
        .ok()
        .and_then(|value| value.as_bool().ok())
        .unwrap_or(false);
    Some(PdfFormGroup {
        isolated: true,
        knockout,
        gray: components == 1,
        cmyk: components == 4,
        cmyk_icc,
    })
}
