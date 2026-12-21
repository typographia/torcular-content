//! Image XObject extraction (T7).
//!
//! Walks a page's `/Resources /XObject` entries and every form XObject's own
//! resources recursively, then asks the caller's
//! [`torcular_display::ImageRasterizer`] for RGBA8: content is L2, the codecs
//! live in the rasteriser (L3), and the host wires the two together, so this
//! crate never depends on `torcular-render`.
//! The stored stream payload is kept verbatim so a DCT image can be written
//! out without re-encoding its pixels.

use std::collections::HashSet;

use torcular_display::{Bpc, ImageRasterizer};
use torcular_syntax::lopdf::Stream;
use torcular_syntax::{Dictionary, Document, Object, ObjectId};

use crate::interp::{
    image_xobject_data, parse_default_color_spaces, DefaultColorSpaces,
};
use crate::page::PageTreeError;

/// Why one image XObject could not be decoded to RGBA8.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageDecodeError {
    /// The image dictionary could not be interpreted (missing or invalid
    /// `/Width`/`/Height`, an unsupported colour space, ...).
    Metadata(String),
    /// The pixel codec failed on the stored payload.
    Codec(String),
}

impl std::fmt::Display for ImageDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Metadata(reason) => write!(f, "image dictionary: {reason}"),
            Self::Codec(reason) => write!(f, "image codec: {reason}"),
        }
    }
}

impl std::error::Error for ImageDecodeError {}

/// One image XObject found on a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedImage {
    /// 1-based page number, matching [`crate::document_info`].
    pub page: u32,
    /// Resource name (`/Im1`, a form's image name, ...).
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// `/BitsPerComponent` (1 for an `/ImageMask`).
    pub bpc: u8,
    /// Declared `/ColorSpace` (`DeviceRGB`, `Indexed`, `ICCBased`, ...), or
    /// `ImageMask` when the entry is a stencil.
    pub colour_space: String,
    /// The last `/Filter` name (`DCTDecode`, `FlateDecode`, ...).
    pub filter: Option<String>,
    /// Straight RGBA8, decoded.  `None` when the image could not be decoded;
    /// [`ExtractedImage::decode_error`] then holds the typed reason.
    pub pixel_data: Option<Vec<u8>>,
    /// The stream payload as stored, after any general-purpose filters but
    /// before the terminal image codec (so a DCT payload stays a JPEG).
    pub raw_bytes: Vec<u8>,
    /// `/ImageMask true`: a one-bit stencil painted with the fill colour.
    pub is_mask: bool,
    /// Typed reason when [`ExtractedImage::pixel_data`] is `None`.
    pub decode_error: Option<ImageDecodeError>,
}

/// Errors that stop a whole page walk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageError {
    /// The page tree could not be resolved.
    PageTree(PageTreeError),
    /// The requested 1-based page does not exist.
    PageNotFound(u32),
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PageTree(error) => write!(f, "page tree: {error}"),
            Self::PageNotFound(page) => write!(f, "no page {page}"),
        }
    }
}

impl std::error::Error for ImageError {}

impl From<PageTreeError> for ImageError {
    fn from(error: PageTreeError) -> Self {
        Self::PageTree(error)
    }
}

/// Collects every image XObject reachable from a page, decoding each to RGBA8.
///
/// Forms are followed through their own `/Resources`; a form without one uses
/// the resources of the stream that invoked it (ISO 32000-1 7.8.3).  Objects
/// are deduplicated by indirect object id, so a self-referential form
/// terminates.
pub fn page_images(
    document: &Document,
    page: u32,
    rasterizer: &dyn ImageRasterizer,
) -> Result<Vec<ExtractedImage>, ImageError> {
    let page_id = document
        .get_pages()
        .get(&page)
        .copied()
        .ok_or(ImageError::PageNotFound(page))?;
    let dictionary = document
        .get_dictionary(page_id)
        .map_err(|_| ImageError::PageNotFound(page))?;
    let mut walker = Walker {
        document,
        page,
        rasterizer,
        visited: HashSet::new(),
        images: Vec::new(),
    };
    if let Some(resources) = inherited_resources(document, dictionary) {
        walker.walk_resources(resources);
    }
    Ok(walker.images)
}

struct Walker<'a> {
    document: &'a Document,
    page: u32,
    /// Host-supplied codec: content extracts, render decodes.
    rasterizer: &'a dyn ImageRasterizer,
    visited: HashSet<ObjectId>,
    images: Vec<ExtractedImage>,
}

impl Walker<'_> {
    fn walk_resources(&mut self, resources: &Dictionary) {
        let Ok(xobjects) = resources
            .get_deref(b"XObject", self.document)
            .and_then(Object::as_dict)
        else {
            return;
        };
        let mut defaults = DefaultColorSpaces::default();
        parse_default_color_spaces(self.document, resources, &mut defaults);
        for (name, value) in xobjects.iter() {
            let stream = match value {
                Object::Reference(id) => {
                    if !self.visited.insert(*id) {
                        continue;
                    }
                    let Ok(stream) = self.document.get_object(*id).and_then(Object::as_stream)
                    else {
                        continue;
                    };
                    stream
                }
                Object::Stream(stream) => stream,
                _ => continue,
            };
            let subtype = stream
                .dict
                .get_opt(b"Subtype")
                .and_then(|object| object.as_name().ok());
            match subtype {
                Some(b"Image") => {
                    let image = self.extract(&String::from_utf8_lossy(name), stream, resources, &defaults);
                    self.images.push(image);
                }
                Some(b"Form") => {
                    let form_resources = stream
                        .dict
                        .get_deref(b"Resources", self.document)
                        .ok()
                        .and_then(|object| object.as_dict().ok())
                        .unwrap_or(resources);
                    self.walk_resources(form_resources);
                }
                _ => {}
            }
        }
    }

    fn extract(
        &self,
        name: &str,
        stream: &Stream,
        resources: &Dictionary,
        defaults: &DefaultColorSpaces,
    ) -> ExtractedImage {
        let dict = &stream.dict;
        let image_mask = dict
            .get_deref(b"ImageMask", self.document)
            .ok()
            .and_then(|object| object.as_bool().ok())
            .unwrap_or(false);
        let declared_width = dict
            .get_deref(b"Width", self.document)
            .ok()
            .and_then(|object| object.as_i64().ok())
            .filter(|value| *value > 0);
        let declared_height = dict
            .get_deref(b"Height", self.document)
            .ok()
            .and_then(|object| object.as_i64().ok())
            .filter(|value| *value > 0);
        let bpc = if image_mask {
            1
        } else {
            dict.get_deref(b"BitsPerComponent", self.document)
                .ok()
                .and_then(|object| object.as_i64().ok())
                .unwrap_or(8)
                .clamp(1, 16) as u8
        };
        let filters = stream.filters().unwrap_or_default();
        let filter = filters
            .last()
            .map(|name| String::from_utf8_lossy(name).into_owned());
        let terminal = filters.iter().any(|name| {
            matches!(
                *name,
                b"DCTDecode" | b"JPXDecode" | b"JBIG2Decode" | b"CCITTFaxDecode"
            )
        });
        let raw_bytes = if terminal {
            stream
                .decompressed_before_image_filter()
                .unwrap_or_else(|_| stream.content.clone())
        } else {
            stream.content.clone()
        };

        let mut width = declared_width.unwrap_or(0) as u32;
        let mut height = declared_height.unwrap_or(0) as u32;
        let mut pixel_data = None;
        let mut decode_error = None;
        match image_xobject_data(self.document, resources, stream, defaults) {
            Some((image, _note)) => {
                width = image.width;
                height = image.height;
                match self.rasterizer.decode(&image, 0, Bpc::Off) {
                    Some((decoded_width, decoded_height, rgba)) => {
                        width = decoded_width;
                        height = decoded_height;
                        pixel_data = Some(rgba);
                    }
                    None => {
                        decode_error = Some(ImageDecodeError::Codec(
                            filter.clone().unwrap_or_else(|| "raw".to_string()),
                        ));
                    }
                }
            }
            None => {
                let reason = if declared_width.is_none() || declared_height.is_none() {
                    "missing or invalid /Width or /Height".to_string()
                } else {
                    "unsupported image dictionary".to_string()
                };
                decode_error = Some(ImageDecodeError::Metadata(reason));
            }
        }

        ExtractedImage {
            page: self.page,
            name: name.to_string(),
            width,
            height,
            bpc,
            colour_space: colour_space_name(self.document, dict, image_mask),
            filter,
            pixel_data,
            raw_bytes,
            is_mask: image_mask,
            decode_error,
        }
    }
}

/// The nearest `/Resources` on the page or an ancestor `/Pages` node
/// (ISO 32000-1 7.7.3.4); malformed `/Parent` links end the walk.
fn inherited_resources<'a>(document: &'a Document, page: &'a Dictionary) -> Option<&'a Dictionary> {
    let mut current = page;
    for _ in 0..256 {
        if let Ok(value) = current.get(b"Resources") {
            return document
                .dereference(value)
                .ok()
                .and_then(|(_, object)| object.as_dict().ok());
        }
        let parent = current.get(b"Parent").and_then(Object::as_reference).ok()?;
        current = document.get_dictionary(parent).ok()?;
    }
    None
}

/// The declared colour space name, or `ImageMask` for a stencil.
fn colour_space_name(document: &Document, dict: &Dictionary, image_mask: bool) -> String {
    if image_mask {
        return "ImageMask".to_string();
    }
    match dict.get_deref(b"ColorSpace", document) {
        Ok(Object::Name(name)) => String::from_utf8_lossy(name).into_owned(),
        Ok(Object::Array(array)) => array
            .first()
            .and_then(|object| object.as_name().ok())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .unwrap_or_else(|| "DeviceRGB".to_string()),
        _ => "DeviceRGB".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, ObjectId};
    use torcular_syntax::Dictionary as PdfDictionary;

    fn finish_page(
        doc: &mut Document,
        resources: Object,
        content: Vec<u8>,
    ) -> ObjectId {
        let pages_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        page_id
    }

    fn xobject_resources(doc: &mut Document, entries: Vec<(&str, ObjectId)>) -> Object {
        let mut xobjects = PdfDictionary::new();
        for (name, id) in entries {
            xobjects.set(name, Object::Reference(id));
        }
        Object::Dictionary(dictionary! { "XObject" => Object::Dictionary(xobjects) })
    }

    fn flate_rgb_image(doc: &mut Document) -> ObjectId {
        // A 16x16 checkerboard that compresses well: red / green.
        let mut pixels = Vec::new();
        for y in 0..16 {
            for x in 0..16 {
                if (x + y) % 2 == 0 {
                    pixels.extend_from_slice(&[255, 0, 0]);
                } else {
                    pixels.extend_from_slice(&[0, 255, 0]);
                }
            }
        }
        let mut stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 16,
                "Height" => 16,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            pixels,
        );
        stream.compress().unwrap();
        assert_eq!(
            stream.dict.get(b"Filter").unwrap().as_name().unwrap(),
            b"FlateDecode"
        );
        doc.add_object(stream)
    }

    fn indexed_image(doc: &mut Document) -> ObjectId {
        doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 2,
                "BitsPerComponent" => 8,
                "ColorSpace" => vec![
                    Object::Name(b"Indexed".to_vec().into()),
                    Object::Name(b"DeviceRGB".to_vec().into()),
                    Object::Integer(1),
                    Object::string_literal(vec![255, 0, 0, 0, 0, 255]),
                ],
            },
            vec![0, 1, 1, 0],
        ))
    }

    fn mask_with_smask(doc: &mut Document) -> ObjectId {
        let smask = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 2,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceGray",
            },
            vec![255, 128, 64, 0],
        ));
        doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 2,
                "ImageMask" => true,
                "SMask" => Object::Reference(smask),
            },
            // Every sample 0 paints, so the /SMask alone drives the alpha.
            vec![0b0000_0000, 0b0000_0000],
        ))
    }

    fn form_image(doc: &mut Document, cycle: bool) -> ObjectId {
        let image = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceGray",
            },
            vec![128],
        ));
        let form_id = doc.new_object_id();
        let mut xobjects = dictionary! { "FIm" => Object::Reference(image) };
        if cycle {
            xobjects.set("Self", Object::Reference(form_id));
        }
        let form = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "Resources" => dictionary! { "XObject" => Object::Dictionary(xobjects) },
            },
            b"q /FIm Do Q".to_vec(),
        );
        doc.objects.insert(form_id, Object::Stream(form));
        form_id
    }

    /// Test codec: deterministic RGBA so the walk, not the codec, is what is
    /// asserted here.  Pixel-exact decoding is covered where the codec lives
    /// (the CLI's `CpuImageRasterizer` tests).
    struct StubRasterizer;

    impl torcular_display::ImageRasterizer for StubRasterizer {
        fn decode(
            &self,
            image: &torcular_display::ImageData,
            _intent: u8,
            _bpc: Bpc,
        ) -> Option<(u32, u32, Vec<u8>)> {
            let len = image.width as usize * image.height as usize * 4;
            Some((image.width, image.height, vec![255u8; len]))
        }
    }

    fn rgba(image: &ExtractedImage) -> &[u8] {
        image.pixel_data.as_deref().expect("decoded pixels")
    }

    #[test]
    fn page_images_decodes_every_shape_once() {
        let mut doc = Document::new();
        let rgb = flate_rgb_image(&mut doc);
        let indexed = indexed_image(&mut doc);
        let mask = mask_with_smask(&mut doc);
        let form = form_image(&mut doc, false);
        let resources = xobject_resources(
            &mut doc,
            vec![("ImRgb", rgb), ("ImIdx", indexed), ("ImMask", mask), ("Fm", form)],
        );
        let page = finish_page(&mut doc, resources, b"".to_vec());

        let images = page_images(&doc, 1, &StubRasterizer).expect("walk");
        assert_eq!(images.len(), 4, "{images:?}");
        assert_eq!(page, doc.get_pages()[&1]);

        let rgb = images.iter().find(|image| image.name == "ImRgb").unwrap();
        assert_eq!((rgb.width, rgb.height, rgb.bpc), (16, 16, 8));
        assert_eq!(rgb.colour_space, "DeviceRGB");
        assert_eq!(rgb.filter.as_deref(), Some("FlateDecode"));
        assert!(!rgb.is_mask);
        assert_eq!(rgba(rgb).len(), 16 * 16 * 4);

        let indexed = images.iter().find(|image| image.name == "ImIdx").unwrap();
        assert_eq!((indexed.width, indexed.height), (2, 2));
        assert_eq!(indexed.colour_space, "Indexed");
        assert_eq!(rgba(indexed).len(), 2 * 2 * 4);

        let mask = images.iter().find(|image| image.name == "ImMask").unwrap();
        assert_eq!(mask.colour_space, "ImageMask");
        assert_eq!(mask.bpc, 1);
        assert!(mask.is_mask);
        // Pixel-exact decoding (stencil paint, /SMask alpha) is covered where
        // the codec lives; here the walk and the metadata are what matter.
        assert_eq!(rgba(mask).len(), mask.width as usize * mask.height as usize * 4);

        let form = images.iter().find(|image| image.name == "FIm").unwrap();
        assert_eq!((form.width, form.height), (1, 1));
        assert_eq!(rgba(form).len(), 4);
    }

    #[test]
    fn a_cyclic_form_resource_terminates_and_dedupes() {
        let mut doc = Document::new();
        let form = form_image(&mut doc, true);
        let resources = xobject_resources(&mut doc, vec![("Fm", form)]);
        finish_page(&mut doc, resources, b"".to_vec());

        let images = page_images(&doc, 1, &StubRasterizer).expect("walk");
        assert_eq!(images.len(), 1, "the self-reference is visited once");
        assert_eq!(images[0].name, "FIm");
    }

    #[test]
    fn a_dct_image_keeps_its_stream_payload() {
        let jpeg = include_bytes!("../../torcular-render/tests/fixtures/embedded-icc-gray.jpg");
        let (width, height) = jpeg_dimensions(jpeg);
        let mut doc = Document::new();
        let image = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => i64::from(width),
                "Height" => i64::from(height),
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceGray",
                "Filter" => "DCTDecode",
            },
            jpeg.to_vec(),
        ));
        let resources = xobject_resources(&mut doc, vec![("Jpeg", image)]);
        finish_page(&mut doc, resources, b"".to_vec());

        let images = page_images(&doc, 1, &StubRasterizer).expect("walk");
        assert_eq!(images.len(), 1);
        let image = &images[0];
        assert_eq!(image.filter.as_deref(), Some("DCTDecode"));
        assert_eq!(image.raw_bytes, jpeg, "the JPEG payload is verbatim");
        let pixels = rgba(image);
        assert_eq!(pixels.len(), width as usize * height as usize * 4);
        assert!(pixels.chunks_exact(4).all(|pixel| pixel[3] == 255));
    }

    fn jpeg_dimensions(data: &[u8]) -> (u32, u32) {
        let mut index = 2;
        while index + 9 < data.len() {
            if data[index] != 0xFF {
                index += 1;
                continue;
            }
            let marker = data[index + 1];
            if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
                let height = u32::from(u16::from_be_bytes([data[index + 5], data[index + 6]]));
                let width = u32::from(u16::from_be_bytes([data[index + 7], data[index + 8]]));
                return (width, height);
            }
            let length = usize::from(u16::from_be_bytes([data[index + 2], data[index + 3]]));
            index += 2 + length;
        }
        panic!("no JPEG SOF marker");
    }
}
