//! Page annotations as data (not appearances).
//!
//! The renderer already paints annotation appearance streams; this module
//! exposes what a viewer needs to build a comments sidebar or an overlay:
//! subtype, rectangle, contents, author, flags, colour, URI and quad points.

use torcular_layout::Rect;
use torcular_syntax::{Document, Object, ObjectId};

use crate::metadata::decode_pdf_string;
use crate::to_micro;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Annotation {
    /// Object id `(object, generation)`; `None` for an inline dictionary.
    /// Editing and deleting address the annotation by this id.
    pub id: Option<(u32, u16)>,
    /// 1-based page carrying the annotation.
    pub page: u32,
    /// `/Subtype` (Text, Highlight, Stamp, Widget, Link, ...).
    pub subtype: String,
    /// `/Rect` in PDF user-space micro-points, normalized.
    pub rect: Option<Rect>,
    pub contents: Option<String>,
    pub author: Option<String>,
    /// `/Subj` subject.
    pub subject: Option<String>,
    /// `/NM` unique name.
    pub name: Option<String>,
    pub flags: u32,
    /// `/CA` opacity in 0..=1, when explicit.
    pub opacity: Option<f32>,
    /// Whether the annotation dictionary carries an `/AP` appearance.
    pub has_appearance: bool,
    /// `/C` in 0..=1.
    pub color: Option<[f32; 3]>,
    /// `/IC` interior/fill colour in 0..=1.
    pub fill_color: Option<[f32; 3]>,
    /// `/A /URI` target when the action is a URI.
    pub uri: Option<String>,
    /// `/BS /W` or `/Border[2]` border width in points, when explicit.
    pub border_width: Option<f32>,
    /// Canonical `/BS /S` border style (`solid`, `dashed`, `beveled`,
    /// `inset`, `underline`); `None` when no border dictionary/array exists.
    pub border_style: Option<String>,
    /// Dash pattern from `/BS /D` or `/Border[3]`.
    pub border_dash: Vec<f32>,
    /// Horizontal/vertical corner radii from `/Border[0]` and `/Border[1]`.
    pub border_radii: Option<[f32; 2]>,
    /// `/QuadPoints` in PDF user space, micro-points, x/y pairs.
    pub quad_points: Vec<[i64; 2]>,
    pub modification_date: Option<String>,
}

pub fn document_annotations(document: &Document) -> Vec<Annotation> {
    let mut annotations = Vec::new();
    for (page, page_id) in document.get_pages() {
        let Ok(page_dict) = document.get_dictionary(page_id) else {
            continue;
        };
        let Ok(annots) = page_dict
            .get_deref(b"Annots", document)
            .and_then(Object::as_array)
        else {
            continue;
        };
        for annot in annots {
            let (id, object) = match annot {
                Object::Reference(id) => (Some(*id), document.get_object(*id).ok()),
                object => (None, Some(object)),
            };
            let Some(Object::Dictionary(dict)) = object else {
                continue;
            };
            annotations.push(annotation_from_dict(document, page, dict, id));
        }
    }
    annotations
}

/// pdf.js `Annotation.setAppearance`: an `/AP` dictionary contributes an
/// appearance only when `/N` is a stream or a state dictionary whose `/AS`
/// state names a stream.
fn annotation_has_appearance(dict: &torcular_syntax::Dictionary, document: &Document) -> bool {
    let Ok(ap) = dict
        .get_deref(b"AP", document)
        .ok()
        .and_then(|object| object.as_dict().ok())
        .ok_or(())
    else {
        return false;
    };
    let Ok(normal) = ap.get_deref(b"N", document) else {
        return false;
    };
    match normal {
        Object::Stream(_) => true,
        Object::Dictionary(states) => {
            let Some(state) = dict
                .get_deref(b"AS", document)
                .ok()
                .and_then(|object| object.as_name().ok())
            else {
                return false;
            };
            matches!(states.get_deref(state, document), Ok(Object::Stream(_)))
        }
        _ => false,
    }
}

pub(crate) fn extracted_border(
    document: &Document,
    dict: &torcular_syntax::Dictionary,
) -> (Option<f32>, Option<String>, Vec<f32>, Option<[f32; 2]>) {
    let border_dictionary = dict
        .get_deref(b"BS", document)
        .ok()
        .and_then(|object| object.as_dict().ok());
    let border_array = dict
        .get_deref(b"Border", document)
        .ok()
        .and_then(|object| object.as_array().ok());
    if border_dictionary.is_none() && border_array.is_none() {
        return (None, None, Vec::new(), None);
    }
    let number_list = |values: &[Object]| -> Vec<f32> {
        values
            .iter()
            .filter_map(|value| {
                document
                    .dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, 100.0) as f32)
            .collect()
    };
    let mut border_width = border_dictionary
        .and_then(|bs| bs.get_deref(b"W", document).ok())
        .and_then(|value| value.as_float().ok())
        .or_else(|| {
            border_array
                .and_then(|array| array.get(2))
                .and_then(|value| value.as_float().ok())
        })
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 100.0) as f32);
    if border_width.is_none() && border_dictionary.is_some() {
        border_width = Some(1.0);
    }
    let bs_dash = border_dictionary
        .and_then(|bs| bs.get_deref(b"D", document).ok())
        .and_then(|object| object.as_array().ok())
        .map(|array| number_list(array))
        .unwrap_or_default();
    let border_dash = if !bs_dash.is_empty() {
        bs_dash
    } else {
        border_array
            .and_then(|array| array.get(3))
            .and_then(|object| object.as_array().ok())
            .map(|array| number_list(array))
            .unwrap_or_default()
    };
    let raw_style = border_dictionary
        .and_then(|bs| bs.get_deref(b"S", document).ok())
        .and_then(|object| object.as_name().ok())
        .map(|name| {
            match name {
                b"S" => "solid",
                b"D" => "dashed",
                b"B" => "beveled",
                b"I" => "inset",
                b"U" => "underline",
                other => return String::from_utf8_lossy(other).to_ascii_lowercase(),
            }
            .to_string()
        });
    let border_style = raw_style.or_else(|| {
        Some(if border_dash.is_empty() {
            "solid".to_string()
        } else {
            "dashed".to_string()
        })
    });
    let border_radii = border_array.and_then(|array| {
        if array.len() < 3 {
            return None;
        }
        let horizontal = document
            .dereference(array.first()?)
            .ok()
            .and_then(|(_, value)| value.as_float().ok())?
            .clamp(0.0, 100.0) as f32;
        let vertical = document
            .dereference(array.get(1)?)
            .ok()
            .and_then(|(_, value)| value.as_float().ok())?
            .clamp(0.0, 100.0) as f32;
        Some([horizontal, vertical])
    });
    (border_width, border_style, border_dash, border_radii)
}

fn annotation_from_dict(
    document: &Document,
    page: u32,
    dict: &torcular_syntax::Dictionary,
    id: Option<ObjectId>,
) -> Annotation {
    let text = |key: &[u8]| {
        dict.get_deref(key, document)
            .ok()
            .and_then(|object| object.as_str().ok())
            .map(decode_pdf_string)
            .filter(|value| !value.is_empty())
    };
    let subtype = dict
        .get_deref(b"Subtype", document)
        .ok()
        .and_then(|object| object.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .unwrap_or_default();
    let rect = dict
        .get_deref(b"Rect", document)
        .ok()
        .and_then(|object| object.as_array().ok())
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|value| {
                    document
                        .dereference(value)
                        .ok()
                        .and_then(|(_, value)| value.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() >= 4).then(|| {
                let m = 1_000_000.0;
                Rect::new(
                    (f64::from(values[0].min(values[2])) * m).round() as i64,
                    (f64::from(values[1].min(values[3])) * m).round() as i64,
                    (f64::from(values[0].max(values[2])) * m).round() as i64,
                    (f64::from(values[1].max(values[3])) * m).round() as i64,
                )
            })
        });
    let colour_array = |key: &[u8]| {
        dict.get_deref(key, document)
            .ok()
            .and_then(|object| object.as_array().ok())
            .and_then(|array| {
                let values = array
                    .iter()
                    .filter_map(|value| {
                        document
                            .dereference(value)
                            .ok()
                            .and_then(|(_, value)| value.as_float().ok())
                    })
                    .collect::<Vec<_>>();
                let value = |index: usize| values.get(index).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                match values.len() {
                    1 => Some([value(0), value(0), value(0)]),
                    3 | 4 => Some([value(0), value(1), value(2)]),
                    _ => None,
                }
            })
    };
    let color = colour_array(b"C");
    let fill_color = colour_array(b"IC");
    let uri = dict
        .get_deref(b"A", document)
        .ok()
        .and_then(|object| object.as_dict().ok())
        .and_then(|action| action.get_deref(b"URI", document).ok())
        .and_then(|value| value.as_str().ok())
        .map(decode_pdf_string);
    let (border_width, border_style, border_dash, border_radii) =
        extracted_border(document, dict);
    let quad_points = dict
        .get_deref(b"QuadPoints", document)
        .ok()
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|value| {
                    document
                        .dereference(value)
                        .ok()
                        .and_then(|(_, value)| value.as_float().ok())
                })
                .collect::<Vec<_>>()
        })
        .map(|values| {
            values
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| [to_micro(f64::from(pair[0])), to_micro(f64::from(pair[1]))])
                .collect()
        })
        .unwrap_or_default();
    Annotation {
        id: id.map(|id| (id.0, id.1)),
        page,
        subtype,
        rect,
        contents: text(b"Contents"),
        author: text(b"T"),
        subject: text(b"Subj"),
        name: text(b"NM"),
        opacity: dict
            .get_deref(b"CA", document)
            .ok()
            .and_then(|object| object.as_float().ok())
            .map(|value| value.clamp(0.0, 1.0)),
        flags: dict
            .get_deref(b"F", document)
            .ok()
            .and_then(|object| object.as_i64().ok())
            .unwrap_or(0)
            .clamp(0, i64::from(u32::MAX)) as u32,
        has_appearance: annotation_has_appearance(dict, document),
        color,
        fill_color,
        uri,
        border_width,
        border_style,
        border_dash,
        border_radii,
        quad_points,
        modification_date: text(b"M"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document as LopdfDocument, Stream, StringFormat};
    use torcular_syntax::Object;

    #[test]
    fn annotations_expose_contents_colour_and_uri() {
        let mut doc = LopdfDocument::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let contents_id = doc.add_object(Stream::new(dictionary! {}, b"".to_vec()));
        let note_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![10.into(), 20.into(), 30.into(), 40.into()],
            "Contents" => Object::String(b"note body".to_vec().into(), StringFormat::Literal),
            "T" => Object::String(b"author".to_vec().into(), StringFormat::Literal),
            "C" => vec![1.into(), 0.into(), 0.into()],
            "BS" => dictionary! {
                "W" => Object::Real(2.0),
                "S" => "D",
                "D" => vec![Object::Real(3.0), Object::Real(1.5)],
            },
        });
        let link_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![50.into(), 20.into(), 90.into(), 40.into()],
            "A" => dictionary! {
                "S" => "URI",
                "URI" => Object::String(b"https://example.com".to_vec().into(), StringFormat::Literal),
            },
            "Border" => vec![Object::Real(1.0), Object::Real(2.0), Object::Real(0.5)],
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(contents_id),
                "Annots" => vec![Object::Reference(note_id), Object::Reference(link_id)],
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);

        let annotations = document_annotations(&doc);
        assert_eq!(annotations.len(), 2);
        let note = annotations
            .iter()
            .find(|annot| annot.subtype == "Text")
            .unwrap();
        assert_eq!(note.page, 1);
        assert_eq!(note.contents.as_deref(), Some("note body"));
        assert_eq!(note.author.as_deref(), Some("author"));
        assert_eq!(note.color, Some([1.0, 0.0, 0.0]));
        let rect = note.rect.unwrap();
        assert_eq!(
            (rect.left, rect.bottom, rect.right, rect.top),
            (10_000_000, 20_000_000, 30_000_000, 40_000_000)
        );
        let link = annotations
            .iter()
            .find(|annot| annot.subtype == "Link")
            .unwrap();
        assert_eq!(link.uri.as_deref(), Some("https://example.com"));
        assert_eq!(note.border_width, Some(2.0));
        assert_eq!(note.border_style.as_deref(), Some("dashed"));
        assert_eq!(note.border_dash, vec![3.0, 1.5]);
        assert_eq!(note.border_radii, None);
        assert_eq!(link.border_width, Some(0.5));
        assert_eq!(link.border_style.as_deref(), Some("solid"));
        assert!(link.border_dash.is_empty());
        assert_eq!(link.border_radii, Some([1.0, 2.0]));
    }
}
