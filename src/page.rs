//! L1 — the page tree and the page attributes Torcular needs at M0.
//!
//! PDF page attributes inherit down the page tree: a `/MediaBox`, `/CropBox`,
//! `/Rotate` or `/UserUnit` on an ancestor applies to every descendant until a
//! closer ancestor overrides it (ISO 32000-1 §7.7.3.4).  The syntax layer
//! gives us objects; this module resolves the inheritance and produces the
//! stable [`DocumentInfo`] the CLI and the layout layer consume.

use torcular_layout::{Coord, PageBox, Rect};
use torcular_syntax::{Document, Object, ObjectId};

/// One page's identity and page-level geometry, in PDF user space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageInfo {
    /// 1-based page number, matching PDF page labels for the common case.
    pub index: u32,
    pub object_id: ObjectId,
    pub page_box: PageBox,
}

/// The document-level information M0 exposes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentInfo {
    pub version: String,
    pub pages: Vec<PageInfo>,
    /// Recoverable issues found while walking the tree (missing optional
    /// attributes, malformed values, broken parents).  A page is still
    /// returned when a default is available.
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageTreeError {
    MissingCatalog,
    MissingPageTree,
}

impl std::fmt::Display for PageTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCatalog => write!(f, "document has no catalog"),
            Self::MissingPageTree => write!(f, "document catalog has no /Pages tree"),
        }
    }
}

impl std::error::Error for PageTreeError {}

/// Walks the page tree and resolves inherited page attributes.
pub fn document_info(doc: &Document) -> Result<DocumentInfo, PageTreeError> {
    let mut diagnostics = Vec::new();
    let catalog = doc.catalog().map_err(|_| PageTreeError::MissingCatalog)?;
    catalog
        .get(b"Pages")
        .map_err(|_| PageTreeError::MissingPageTree)?;

    let pages = doc
        .get_pages()
        .into_iter()
        .map(|(index, id)| page_info(doc, index, id, &mut diagnostics))
        .collect::<Result<Vec<_>, _>>()?;

    Ok(DocumentInfo {
        version: doc.version.clone(),
        pages,
        diagnostics,
    })
}

fn page_info(
    doc: &Document,
    index: u32,
    id: ObjectId,
    diagnostics: &mut Vec<String>,
) -> Result<PageInfo, PageTreeError> {
    let page = match doc.get_dictionary(id) {
        Ok(page) => page,
        Err(_) => {
            diagnostics.push(format!(
                "page {index}: dictionary {} {} is missing, using a blank US Letter page",
                id.0, id.1
            ));
            return Ok(PageInfo {
                index,
                object_id: id,
                page_box: PageBox::default(),
            });
        }
    };

    let media = inherited(doc, page, b"MediaBox")
        .and_then(|object| rect_from_object(doc, object, index, "MediaBox", diagnostics))
        .unwrap_or_else(|| {
            diagnostics.push(format!("page {index}: missing /MediaBox, using US Letter"));
            Rect::new(0, 0, 612 * 1_000_000, 792 * 1_000_000)
        });

    // The visible box is CropBox intersected with MediaBox (pdfium
    // cpdf_page.cpp:436-470; pdf.js document.js:234-249).  An empty crop
    // falls back to MediaBox rather than producing a zero-sized page.
    let crop = inherited(doc, page, b"CropBox")
        .and_then(|object| rect_from_object(doc, object, index, "CropBox", diagnostics))
        .unwrap_or(media);
    let crop = Rect::new(
        crop.left.max(media.left),
        crop.bottom.max(media.bottom),
        crop.right.min(media.right),
        crop.top.min(media.top),
    );
    let crop = if crop.width() > 0 && crop.height() > 0 {
        crop
    } else {
        diagnostics.push(format!(
            "page {index}: /CropBox does not intersect /MediaBox, using /MediaBox"
        ));
        media
    };

    let rotate = inherited(doc, page, b"Rotate")
        .and_then(|object| object.as_i64().ok())
        .map(|value| normalize_rotate(value, index, diagnostics))
        .unwrap_or(0);

    // /UserUnit is page-local, not inherited (ISO 32000-1 Table 30; pdf.js
    // document.js:189-232).
    let user_unit_micro = match page.get(b"UserUnit").ok() {
        None => 1_000_000,
        Some(object) => object
            .as_float()
            .ok()
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| (f64::from(value) * 1_000_000.0).round() as Coord)
            .unwrap_or_else(|| {
                diagnostics.push(format!("page {index}: invalid /UserUnit, using 1.0"));
                1_000_000
            }),
    };

    Ok(PageInfo {
        index,
        object_id: id,
        page_box: PageBox {
            media,
            crop,
            rotate,
            user_unit_micro,
        },
    })
}

/// Finds the nearest ancestor value for `key`, starting at the page itself.
/// A malformed `/Parent` ends the walk rather than failing the page.
fn inherited<'a>(
    doc: &'a Document,
    page: &'a torcular_syntax::Dictionary,
    key: &[u8],
) -> Option<&'a Object> {
    let mut current = page;
    for _ in 0..256 {
        if let Ok(value) = current.get(key) {
            return doc.dereference(value).ok().map(|(_, object)| object);
        }
        let parent_id = current.get(b"Parent").and_then(Object::as_reference).ok()?;
        current = doc.get_dictionary(parent_id).ok()?;
    }
    None
}

fn rect_from_object(
    doc: &Document,
    object: &Object,
    page: u32,
    key: &str,
    diagnostics: &mut Vec<String>,
) -> Option<Rect> {
    let (_, object) = doc.dereference(object).ok()?;
    let array = object.as_array().ok()?;
    if array.len() < 4 {
        diagnostics.push(format!(
            "page {page}: /{key} has {} values, expected 4",
            array.len()
        ));
        return None;
    }

    let mut values = [0 as Coord; 4];
    for (slot, object) in values.iter_mut().zip(array.iter()) {
        let (_, object) = doc.dereference(object).ok()?;
        let value = object.as_float().ok()?;
        if !value.is_finite() {
            diagnostics.push(format!("page {page}: /{key} contains a non-finite value"));
            return None;
        }
        *slot = (f64::from(value) * 1_000_000.0).round() as Coord;
    }

    // Some producers write the corners in the opposite order.  Normalise so
    // downstream code can assume left <= right and bottom <= top.
    let rect = Rect::new(
        values[0].min(values[2]),
        values[1].min(values[3]),
        values[0].max(values[2]),
        values[1].max(values[3]),
    );
    if rect.width() <= 0 || rect.height() <= 0 {
        diagnostics.push(format!("page {page}: /{key} has zero area, ignoring it"));
        return None;
    }
    Some(rect)
}

fn normalize_rotate(value: i64, page: u32, diagnostics: &mut Vec<String>) -> i32 {
    let normalized = value.rem_euclid(360);
    if normalized % 90 != 0 {
        diagnostics.push(format!(
            "page {page}: /Rotate {value} is not a multiple of 90, using 0"
        ));
        return 0;
    }
    normalized as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;

    fn doc_with_inherited_box() -> Document {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let crop = vec![
            Object::Integer(10),
            Object::Integer(20),
            Object::Integer(590),
            Object::Integer(780),
        ];
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "CropBox" => crop,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "Rotate" => 90,
            "UserUnit" => 2,
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc
    }

    #[test]
    fn inherits_page_attributes_from_the_pages_node() {
        let info = document_info(&doc_with_inherited_box()).unwrap();
        assert_eq!(info.pages.len(), 1);

        let page = &info.pages[0];
        assert_eq!(page.index, 1);
        assert_eq!(
            page.page_box.media,
            Rect::new(0, 0, 600_000_000, 800_000_000)
        );
        assert_eq!(
            page.page_box.crop,
            Rect::new(10_000_000, 20_000_000, 590_000_000, 780_000_000)
        );
        assert_eq!(page.page_box.rotate, 90);
        // /UserUnit is page-local; the /Pages value is not inherited.
        assert_eq!(page.page_box.user_unit_micro, 1_000_000);
        assert!(info.diagnostics.is_empty());
    }

    #[test]
    fn a_page_value_overrides_an_inherited_one() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 300.into(), 400.into()],
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let info = document_info(&doc).unwrap();
        assert_eq!(
            info.pages[0].page_box.media,
            Rect::new(0, 0, 300_000_000, 400_000_000)
        );
    }

    #[test]
    fn crop_box_is_intersected_with_media_box() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "CropBox" => vec![(-100).into(), (-100).into(), 700.into(), 900.into()],
        });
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
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let info = document_info(&doc).unwrap();
        assert_eq!(
            info.pages[0].page_box.crop,
            Rect::new(0, 0, 600 * 1_000_000, 800 * 1_000_000)
        );
    }

    #[test]
    fn page_tree_keeps_typeless_leaves_and_kidless_pages() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let typeless = doc.add_object(dictionary! {});
        let kidless_id = doc.new_object_id();
        doc.objects.insert(
            kidless_id,
            Object::Dictionary(dictionary! { "Type" => "Pages" }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![
                    Object::Reference(typeless),
                    Object::Reference(kidless_id),
                ],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);

        let info = document_info(&doc).unwrap();
        assert_eq!(info.pages.len(), 2, "{:?}", info.pages);
    }

    #[test]
    fn page_tree_skips_a_self_referencing_pages_node() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![
                    Object::Reference(pages_id),
                    Object::Reference(page_id),
                ],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);

        let info = document_info(&doc).unwrap();
        assert_eq!(info.pages.len(), 1);
    }

    #[test]
    fn missing_media_box_falls_back_and_reports() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let info = document_info(&doc).unwrap();
        assert_eq!(
            info.pages[0].page_box.media,
            Rect::new(0, 0, 612_000_000, 792_000_000)
        );
        assert!(info
            .diagnostics
            .iter()
            .any(|line| line.contains("MediaBox")));
    }

    #[test]
    fn rotates_are_normalised() {
        assert_eq!(normalize_rotate(450, 1, &mut Vec::new()), 90);
        assert_eq!(normalize_rotate(-90, 1, &mut Vec::new()), 270);
        assert_eq!(normalize_rotate(45, 1, &mut Vec::new()), 0);
    }
}
