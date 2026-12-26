use super::*;
use crate::ps_vm::pdf_resources::{build_page_resources, inline_image_spec, ResourceMaps};
use crate::ps_vm::{
    compile_program, parse_ps_program, ContextRegisters, ImageAlphaKind, ImageFilter, ImageSpec,
    PageSnapshot, RunOutcome, Vm, VmCheckpoint, VmError, VmMode,
};
use std::sync::Arc;
use torcular_syntax::lopdf::{dictionary, Dictionary, Object, Stream};

fn page_document<F>(build_resources: F, content: &[u8]) -> (torcular_syntax::Document, ObjectId)
where
    F: FnOnce(&mut torcular_syntax::Document) -> Dictionary,
{
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let resources = build_resources(&mut document);
    let content_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => resources,
    });
    document.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = document.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    document.trailer.set("Root", catalog_id);
    (document, page_id)
}

fn image_resource_entry(
    document: &mut torcular_syntax::Document,
    dict: Dictionary,
    data: Vec<u8>,
) -> Object {
    document.add_object(Stream::new(dict, data)).into()
}

fn image_spec_by_name<'a>(
    resources: &ResourceMaps,
    images: &'a [(u32, ImageSpec)],
    name: &[u8],
) -> &'a ImageSpec {
    let id = resources
        .images
        .get(name)
        .copied()
        .unwrap_or_else(|| panic!("image {:?} missing", String::from_utf8_lossy(name)));
    &images
        .iter()
        .find(|(entry_id, _)| *entry_id == id)
        .expect("image entry")
        .1
}

fn lab_bytes(values: [f32; 3]) -> [u8; 3] {
    let rgba = crate::interp::lab_to_rgba(&values);
    [
        (rgba[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba[2].clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

#[test]
fn xobject_one_bit_gray_honors_row_padding() {
    let (document, page_id) = page_document(
        |document| {
            let image = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 3,
                    "Height" => 2,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 1,
                },
                vec![0b1010_0000, 0b0100_0000],
            );
            dictionary! { "XObject" => dictionary! { "Im1" => image } }
        },
        b"/Im1 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let spec = image_spec_by_name(&resources, &images, b"Im1");
    assert_eq!((spec.width, spec.height, spec.components), (3, 2, 1));
    assert_eq!(spec.filter, ImageFilter::Raw);
    assert_eq!(spec.data, vec![255, 0, 255, 0, 255, 0]);
}

#[test]
fn xobject_two_four_and_sixteen_bit_samples_normalize() {
    let (document, page_id) = page_document(
        |document| {
            let rgb2 = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 2,
                },
                vec![0x1B, 0xC0],
            );
            let gray4 = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 3,
                    "Height" => 1,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 4,
                },
                vec![0x01, 0xF0],
            );
            let rgb16 = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 16,
                },
                vec![0x00, 0x00, 0x80, 0x00, 0xFF, 0xFF],
            );
            dictionary! {
                "XObject" => dictionary! {
                    "Im2" => rgb2,
                    "Im4" => gray4,
                    "Im16" => rgb16,
                }
            }
        },
        b"/Im2 Do /Im4 Do /Im16 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let rgb2 = image_spec_by_name(&resources, &images, b"Im2");
    assert_eq!((rgb2.width, rgb2.height, rgb2.components), (2, 1, 3));
    assert_eq!(rgb2.data, vec![0, 85, 170, 255, 255, 0]);
    let gray4 = image_spec_by_name(&resources, &images, b"Im4");
    assert_eq!((gray4.width, gray4.height, gray4.components), (3, 1, 1));
    assert_eq!(gray4.data, vec![0, 17, 255]);
    let rgb16 = image_spec_by_name(&resources, &images, b"Im16");
    assert_eq!((rgb16.width, rgb16.height, rgb16.components), (1, 1, 3));
    assert_eq!(rgb16.data, vec![0, 128, 255]);
}

#[test]
fn xobject_decode_range_maps_and_inverts_samples() {
    let (document, page_id) = page_document(
        |document| {
            let inverted = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 3,
                    "Height" => 1,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                    "Decode" => vec![1.into(), 0.into()],
                },
                vec![0, 128, 255],
            );
            let shifted = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 4,
                    "Decode" => vec![0.5.into(), 1.0.into()],
                },
                vec![0x0F],
            );
            dictionary! {
                "XObject" => dictionary! { "Inv" => inverted, "Shift" => shifted }
            }
        },
        b"/Inv Do /Shift Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let inverted = image_spec_by_name(&resources, &images, b"Inv");
    assert_eq!(inverted.data, vec![255, 127, 0]);
    let shifted = image_spec_by_name(&resources, &images, b"Shift");
    assert_eq!(shifted.data, vec![128, 255]);
}

#[test]
fn xobject_image_masks_default_to_one_bit_and_honor_decode_inversion() {
    let (document, page_id) = page_document(
        |document| {
            let mask = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 5,
                    "Height" => 2,
                    "ImageMask" => true,
                },
                vec![0b1010_1000, 0b0101_0000],
            );
            let inverted = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 5,
                    "Height" => 1,
                    "ImageMask" => true,
                    "BitsPerComponent" => 1,
                    "Decode" => vec![1.into(), 0.into()],
                },
                vec![0b1010_1000],
            );
            dictionary! {
                "XObject" => dictionary! { "M1" => mask, "M2" => inverted }
            }
        },
        b"/M1 Do /M2 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let mask = image_spec_by_name(&resources, &images, b"M1");
    assert_eq!((mask.width, mask.height, mask.components), (5, 2, 1));
    assert_eq!(mask.filter, ImageFilter::Mask);
    assert_eq!(mask.data, vec![0, 255, 0, 255, 0, 255, 0, 255, 0, 255]);
    let inverted = image_spec_by_name(&resources, &images, b"M2");
    assert_eq!(inverted.filter, ImageFilter::Mask);
    assert_eq!(inverted.data, vec![255, 0, 255, 0, 255]);
}

#[test]
fn inline_low_bit_gray_rgb_mask_and_decode() {
    let resources = ResourceMaps::default();
    let content = b"BI /W 3 /H 2 /BPC 1 /CS /G ID \xA0\x40 EI \
        BI /W 3 /H 1 /BPC 4 /CS /G ID \x01\xF0 EI \
        BI /W 1 /H 1 /BPC 16 /CS /RGB ID \x00\x00\x80\x00\xFF\xFF EI \
        BI /W 5 /H 1 /BPC 1 /IM true ID \xA8 EI \
        BI /W 5 /H 1 /BPC 1 /IM true /D [1 0] ID \xA8 EI";
    let lowered = lower_full(content, &resources, 1, None).expect("lower inline images");
    assert_eq!(lowered.images.len(), 5);

    let gray1 = &lowered.images[0].1;
    assert_eq!((gray1.width, gray1.height, gray1.components), (3, 2, 1));
    assert_eq!(gray1.data, vec![255, 0, 255, 0, 255, 0]);

    let gray4 = &lowered.images[1].1;
    assert_eq!((gray4.width, gray4.height, gray4.components), (3, 1, 1));
    assert_eq!(gray4.data, vec![0, 17, 255]);

    let rgb16 = &lowered.images[2].1;
    assert_eq!((rgb16.width, rgb16.height, rgb16.components), (1, 1, 3));
    assert_eq!(rgb16.data, vec![0, 128, 255]);

    let mask = &lowered.images[3].1;
    assert_eq!(mask.filter, ImageFilter::Mask);
    assert_eq!(mask.data, vec![0, 255, 0, 255, 0]);

    let inverted = &lowered.images[4].1;
    assert_eq!(inverted.filter, ImageFilter::Mask);
    assert_eq!(inverted.data, vec![255, 0, 255, 0, 255]);
}

#[test]
fn xobject_non_device_colour_spaces_convert_sub_byte_samples() {
    let (document, page_id) = page_document(
        |document| {
            let indexed = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 3,
                    "Height" => 1,
                    "ColorSpace" => Object::Array(vec![
                        Object::Name("Indexed".into()),
                        Object::Name("DeviceRGB".into()),
                        Object::Integer(2),
                        Object::string_literal(vec![255, 0, 0, 0, 255, 0, 0, 0, 255]),
                    ]),
                    "BitsPerComponent" => 4,
                },
                vec![0x01, 0x20],
            );
            let lab = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => Object::Array(vec![
                        Object::Name("Lab".into()),
                        Object::Dictionary(dictionary! {
                            "WhitePoint" => vec![0.9505.into(), 1.0.into(), 1.089.into()],
                            "Range" => vec![(-100).into(), 100.into(), (-100).into(), 100.into()],
                        }),
                    ]),
                    "BitsPerComponent" => 4,
                },
                vec![0xFF, 0xF0, 0x00],
            );
            let separation = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => Object::Array(vec![
                        Object::Name("Separation".into()),
                        Object::Name("Spot".into()),
                        Object::Name("DeviceRGB".into()),
                        Object::Dictionary(dictionary! {
                            "FunctionType" => 2,
                            "Domain" => vec![0.into(), 1.into()],
                            "C0" => vec![0.into(), 0.into(), 0.into()],
                            "C1" => vec![1.into(), 0.into(), 0.into()],
                            "N" => 1,
                        }),
                    ]),
                    "BitsPerComponent" => 4,
                },
                vec![0x0F],
            );
            let device_n = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 3,
                    "Height" => 1,
                    "ColorSpace" => Object::Array(vec![
                        Object::Name("DeviceN".into()),
                        Object::Array(vec![Object::Name("A".into()), Object::Name("B".into())]),
                        Object::Name("DeviceRGB".into()),
                        Object::Dictionary(dictionary! {
                            "FunctionType" => 2,
                            "Domain" => vec![0.into(), 1.into()],
                            "C0" => vec![0.into(), 0.into(), 0.into()],
                            "C1" => vec![1.into(), 0.into(), 0.into()],
                            "N" => 1,
                        }),
                    ]),
                    "BitsPerComponent" => 2,
                },
                vec![0x3C, 0x30],
            );
            dictionary! {
                "XObject" => dictionary! {
                    "Idx" => indexed,
                    "Lab" => lab,
                    "Sep" => separation,
                    "DevN" => device_n,
                }
            }
        },
        b"/Idx Do /Lab Do /Sep Do /DevN Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let indexed = image_spec_by_name(&resources, &images, b"Idx");
    assert_eq!(
        (indexed.width, indexed.height, indexed.components),
        (3, 1, 3)
    );
    assert_eq!(indexed.data, vec![255, 0, 0, 0, 255, 0, 0, 0, 255]);

    let lab = image_spec_by_name(&resources, &images, b"Lab");
    assert_eq!((lab.width, lab.height, lab.components), (2, 1, 3));
    let mut expected = Vec::new();
    expected.extend_from_slice(&lab_bytes([100.0, 127.0, 127.0]));
    expected.extend_from_slice(&lab_bytes([0.0, -128.0, -128.0]));
    assert_eq!(lab.data, expected);

    let separation = image_spec_by_name(&resources, &images, b"Sep");
    assert_eq!(
        (separation.width, separation.height, separation.components),
        (2, 1, 3)
    );
    assert_eq!(separation.data, vec![0, 0, 0, 255, 0, 0]);

    let device_n = image_spec_by_name(&resources, &images, b"DevN");
    assert_eq!(
        (device_n.width, device_n.height, device_n.components),
        (3, 1, 3)
    );
    assert_eq!(device_n.data, vec![0, 0, 0, 255, 0, 0, 0, 0, 0]);
}

#[test]
fn inline_indexed_four_bit_samples_use_palette() {
    let resources = ResourceMaps::default();
    let content = b"BI /W 3 /H 1 /BPC 4 /CS [/Indexed /RGB 2 <FF000000FF000000FF>] ID \x01\x20 EI";
    let lowered = lower_full(content, &resources, 1, None).expect("indexed inline");
    let spec = &lowered.images[0].1;
    assert_eq!((spec.width, spec.height, spec.components), (3, 1, 3));
    assert_eq!(spec.data, vec![255, 0, 0, 0, 255, 0, 0, 0, 255]);
}

#[test]
fn inline_separation_and_device_n_sub_byte_samples_convert() {
    let resources = ResourceMaps::default();
    let content = b"BI /W 2 /H 1 /BPC 4 /CS [/Separation /Spot /RGB << /FunctionType 2 /C0 [0 0 0] /C1 [1 0 0] /N 1 >>] ID \x0F EI \
        BI /W 3 /H 1 /BPC 2 /CS [/DeviceN [/A /B] /RGB << /FunctionType 2 /C0 [0 0 0] /C1 [0 1 0] /N 1 >>] ID \x3C\x30 EI";
    let lowered = lower_full(content, &resources, 1, None).expect("inline device colour spaces");
    assert_eq!(lowered.images.len(), 2);
    let separation = &lowered.images[0].1;
    assert_eq!(
        (separation.width, separation.height, separation.components),
        (2, 1, 3)
    );
    assert_eq!(separation.data, vec![0, 0, 0, 255, 0, 0]);
    let device_n = &lowered.images[1].1;
    assert_eq!(
        (device_n.width, device_n.height, device_n.components),
        (3, 1, 3)
    );
    assert_eq!(device_n.data, vec![0, 0, 0, 0, 255, 0, 0, 0, 0]);
}

#[test]
fn filter_chains_strip_general_decoders_before_terminal_codecs() {
    let (document, page_id) = page_document(
        |document| {
            let image = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "Filter" => vec![
                        Object::Name("ASCIIHexDecode".into()),
                        Object::Name("DCTDecode".into()),
                    ],
                },
                b"ffd8ffd9>".to_vec(),
            );
            dictionary! { "XObject" => dictionary! { "Im1" => image } }
        },
        b"/Im1 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let spec = image_spec_by_name(&resources, &images, b"Im1");
    assert_eq!(spec.filter, ImageFilter::Dct);
    assert_eq!(spec.data, vec![0xff, 0xd8, 0xff, 0xd9]);

    let resources = ResourceMaps::default();
    let content = b"BI /W 1 /H 1 /BPC 8 /CS /RGB /F [/AHx /DCT] ID ffd8ffd9> EI";
    let lowered = lower_full(content, &resources, 1, None).expect("filtered inline dct");
    let spec = &lowered.images[0].1;
    assert_eq!(spec.filter, ImageFilter::Dct);
    assert_eq!(spec.components, 3);
    assert_eq!(spec.data, vec![0xff, 0xd8, 0xff, 0xd9]);
}

#[test]
fn raw_xobject_smask_combines_grayscale_alpha() {
    let (document, page_id) = page_document(
        |document| {
            let rgb_mask = document.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                },
                vec![0, 255],
            ));
            let rgb = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "SMask" => rgb_mask,
                },
                vec![10, 20, 30, 40, 50, 60],
            );
            let gray_mask = document.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                },
                vec![200],
            ));
            let gray = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                    "SMask" => gray_mask,
                },
                vec![100],
            );
            dictionary! { "XObject" => dictionary! { "RGB" => rgb, "Gray" => gray } }
        },
        b"/RGB Do /Gray Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let rgb = image_spec_by_name(&resources, &images, b"RGB");
    assert_eq!((rgb.width, rgb.height, rgb.components), (2, 1, 4));
    assert_eq!(rgb.filter, ImageFilter::Raw);
    assert_eq!(rgb.data, vec![10, 20, 30, 0, 40, 50, 60, 255]);
    let gray = image_spec_by_name(&resources, &images, b"Gray");
    assert_eq!((gray.width, gray.height, gray.components), (1, 1, 4));
    assert_eq!(gray.data, vec![100, 100, 100, 200]);
}

#[test]
fn codec_xobject_smask_and_mask_keep_alpha_metadata() {
    let (document, page_id) = page_document(
        |document| {
            let smask = document.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                    "Matte" => vec![0.25.into(), 0.5.into(), 0.75.into()],
                },
                vec![0, 200],
            ));
            let masked = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "Filter" => "DCTDecode",
                    "SMask" => smask,
                },
                vec![0xff, 0xd8, 0xff, 0xd9],
            );
            let colour_keyed = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "Filter" => "DCTDecode",
                    "Mask" => vec![0.into(), 10.into(), 0.into(), 20.into(), 0.into(), 30.into()],
                },
                vec![0xff, 0xd8, 0xff, 0xd9],
            );
            dictionary! {
                "XObject" => dictionary! {
                    "Masked" => masked,
                    "Keyed" => colour_keyed,
                }
            }
        },
        b"/Masked Do /Keyed Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let masked = image_spec_by_name(&resources, &images, b"Masked");
    assert_eq!(masked.filter, ImageFilter::Dct);
    assert_eq!(masked.data, vec![0xff, 0xd8, 0xff, 0xd9]);
    let alpha = masked.alpha.clone().expect("codec SMask metadata");
    assert_eq!(
        alpha.kind,
        ImageAlphaKind::Coverage {
            width: 2,
            height: 1,
            data: vec![0, 200],
        }
    );
    assert_eq!(alpha.matte, Some([63.75, 127.5, 191.25]));

    let keyed = image_spec_by_name(&resources, &images, b"Keyed");
    assert_eq!(keyed.filter, ImageFilter::Dct);
    assert_eq!(
        keyed.alpha.clone().expect("codec /Mask metadata").kind,
        ImageAlphaKind::Ranges {
            bits: 8,
            components: 3,
            ranges: vec![0, 10, 0, 20, 0, 30],
        }
    );
}

fn jpeg_frame_dimensions(data: &[u8]) -> (u32, u32) {
    let mut offset = 2usize;
    while offset + 9 <= data.len() {
        if data[offset] != 0xFF {
            break;
        }
        let marker = data[offset + 1];
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            offset += 2;
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        let length = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) {
            let height = u32::from(u16::from_be_bytes([data[offset + 5], data[offset + 6]]));
            let width = u32::from(u16::from_be_bytes([data[offset + 7], data[offset + 8]]));
            return (width, height);
        }
        offset += 2 + length;
    }
    panic!("JPEG fixture has no SOF frame");
}

#[test]
fn non_device_dct_image_decodes_and_converts_indexed_palette() {
    let jpeg =
        include_bytes!("../../../../../torcular-render/tests/fixtures/embedded-icc-gray.jpg");
    let (width, height) = jpeg_frame_dimensions(jpeg);
    let mut palette = Vec::with_capacity(256 * 3);
    for value in 0..=255u8 {
        palette.extend_from_slice(&[value, 0, 0]);
    }
    let (document, page_id) = page_document(
        |document| {
            let image = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => i64::from(width),
                    "Height" => i64::from(height),
                    "BitsPerComponent" => 8,
                    "ColorSpace" => vec![
                        Object::Name("Indexed".into()),
                        Object::Name("DeviceRGB".into()),
                        255.into(),
                        Object::string_literal(palette.clone()),
                    ],
                    "Filter" => "DCTDecode",
                },
                jpeg.to_vec(),
            );
            dictionary! { "XObject" => dictionary! { "Im1" => image } }
        },
        b"/Im1 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let spec = image_spec_by_name(&resources, &images, b"Im1");
    assert_eq!(
        (spec.width, spec.height, spec.components),
        (width, height, 3)
    );
    assert_eq!(spec.filter, ImageFilter::Raw);
    assert_eq!(spec.data.len(), width as usize * height as usize * 3);
    for pixel in spec.data.chunks_exact(3) {
        assert_eq!(pixel[1], 0);
        assert_eq!(pixel[2], 0);
    }
    assert!(
        spec.data.chunks_exact(3).any(|pixel| pixel[0] != 0),
        "decoded grayscale indices should map through the palette"
    );
}

#[test]
fn non_device_jpx_image_decodes_and_converts_devicen_tints() {
    let jpx = include_bytes!("../../../../tests/fixtures/cmyk_magenta.jp2");
    let (document, page_id) = page_document(
        |document| {
            let image = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "BitsPerComponent" => 8,
                    "ColorSpace" => vec![
                        Object::Name("DeviceN".into()),
                        Object::Array(vec![
                            Object::Name("Cyan".into()),
                            Object::Name("Magenta".into()),
                            Object::Name("Yellow".into()),
                            Object::Name("Black".into()),
                        ]),
                        Object::Name("DeviceCMYK".into()),
                    ],
                    "Filter" => "JPXDecode",
                },
                jpx.to_vec(),
            );
            dictionary! { "XObject" => dictionary! { "Im1" => image } }
        },
        b"/Im1 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let spec = image_spec_by_name(&resources, &images, b"Im1");
    assert_eq!((spec.width, spec.height, spec.components), (1, 1, 4));
    assert_eq!(spec.filter, ImageFilter::Raw);
    assert_eq!(spec.data, vec![0, 255, 0, 0]);
}

#[test]
fn non_device_jpx_image_extracts_embedded_alpha_coverage() {
    let jpx = include_bytes!("../../../../tests/fixtures/jp2-gray-alpha.jp2");
    let settings = hayro_jpeg2000::DecodeSettings::default();
    let image = hayro_jpeg2000::Image::new(jpx, &settings).expect("jpx fixture");
    let (width, height) = (image.width(), image.height());
    assert!(image.has_alpha());
    let mut palette = Vec::with_capacity(256 * 3);
    for value in 0..=255u8 {
        palette.extend_from_slice(&[value, 0, 0]);
    }
    let (document, page_id) = page_document(
        |document| {
            let image = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => i64::from(width),
                    "Height" => i64::from(height),
                    "BitsPerComponent" => 8,
                    "ColorSpace" => vec![
                        Object::Name("Indexed".into()),
                        Object::Name("DeviceRGB".into()),
                        255.into(),
                        Object::string_literal(palette.clone()),
                    ],
                    "Filter" => "JPXDecode",
                },
                jpx.to_vec(),
            );
            dictionary! { "XObject" => dictionary! { "Im1" => image } }
        },
        b"/Im1 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let spec = image_spec_by_name(&resources, &images, b"Im1");
    assert_eq!(
        (spec.width, spec.height, spec.components),
        (width, height, 4)
    );
    assert_eq!(spec.filter, ImageFilter::Raw);
    assert_eq!(spec.data.len(), width as usize * height as usize * 4);
    for pixel in spec.data.chunks_exact(4) {
        assert_eq!(pixel[1], 0);
        assert_eq!(pixel[2], 0);
    }
    let alphas: std::collections::BTreeSet<u8> =
        spec.data.chunks_exact(4).map(|pixel| pixel[3]).collect();
    assert!(alphas.len() > 1, "fixture alpha should vary: {alphas:?}");
}

#[test]
fn non_device_ccitt_image_decodes_group4_bits_into_indexed_palette() {
    let data = vec![
        38, 174, 221, 132, 8, 42, 77, 82, 76, 116, 8, 37, 73, 192, 4, 0, 64,
    ];
    let (document, page_id) = page_document(
        |document| {
            let image = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 8,
                    "Height" => 8,
                    "BitsPerComponent" => 1,
                    "ColorSpace" => vec![
                        Object::Name("Indexed".into()),
                        Object::Name("DeviceRGB".into()),
                        1.into(),
                        Object::string_literal(vec![255, 0, 0, 0, 0, 255]),
                    ],
                    "Filter" => "CCITTFaxDecode",
                    "DecodeParms" => dictionary! {
                        "K" => -1,
                        "Columns" => 8,
                        "BlackIs1" => false,
                    },
                },
                data,
            );
            dictionary! { "XObject" => dictionary! { "Im1" => image } }
        },
        b"/Im1 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let spec = image_spec_by_name(&resources, &images, b"Im1");
    assert_eq!((spec.width, spec.height, spec.components), (8, 8, 3));
    assert_eq!(spec.filter, ImageFilter::Raw);
    assert_eq!(
        &spec.data[..24],
        &[255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255,]
    );
}

#[test]
fn non_device_ccitt_group3_image_decodes_eol_and_bare_rows() {
    let framed = vec![
        0x00, 0x19, 0x80, 0x09, 0xaa, 0x1d, 0x0e, 0x87, 0x43, 0x80, 0x09, 0xaf, 0x18, 0xe0,
    ];
    let mut expected = Vec::new();
    for row in [
        [1u8; 8],
        [0, 1, 0, 1, 0, 1, 0, 1],
        [0, 0, 1, 1, 1, 0, 0, 1],
    ] {
        for bit in row {
            expected.extend_from_slice(if bit == 0 {
                &[255, 0, 0]
            } else {
                &[0, 0, 255]
            });
        }
    }
    for (data, eol) in [
        (framed.clone(), true),
        (
            vec![0x99, 0xaa, 0x1d, 0x0e, 0x87, 0x43, 0x9a, 0xf1, 0x8e],
            false,
        ),
    ] {
        let (document, page_id) = page_document(
            |document| {
                let image = image_resource_entry(
                    document,
                    dictionary! {
                        "Type" => "XObject",
                        "Subtype" => "Image",
                        "Width" => 8,
                        "Height" => 3,
                        "BitsPerComponent" => 1,
                        "ColorSpace" => vec![
                            Object::Name("Indexed".into()),
                            Object::Name("DeviceRGB".into()),
                            1.into(),
                            Object::string_literal(vec![255, 0, 0, 0, 0, 255]),
                        ],
                        "Filter" => "CCITTFaxDecode",
                        "DecodeParms" => dictionary! {
                            "K" => 0,
                            "Columns" => 8,
                            "BlackIs1" => false,
                            "EndOfLine" => eol,
                        },
                    },
                    data,
                );
                dictionary! { "XObject" => dictionary! { "Im1" => image } }
            },
            b"/Im1 Do",
        );
        let (resources, _, images) = build_page_resources(&document, page_id);
        let spec = image_spec_by_name(&resources, &images, b"Im1");
        assert_eq!((spec.width, spec.height, spec.components), (8, 3, 3));
        assert_eq!(spec.filter, ImageFilter::Raw);
        assert_eq!(spec.data, expected);
    }
}

#[test]
fn non_device_ccitt_group3_mixed_image_decodes_2d_rows() {
    let data = vec![0x00, 0x1c, 0xc0, 0x05, 0x00, 0x11, 0x35, 0x14];
    let expected = vec![
        0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255,
        0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255,
        255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0,
    ];
    let (document, page_id) = page_document(
        |document| {
            let image = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 8,
                    "Height" => 3,
                    "BitsPerComponent" => 1,
                    "ColorSpace" => vec![
                        Object::Name("Indexed".into()),
                        Object::Name("DeviceRGB".into()),
                        1.into(),
                        Object::string_literal(vec![255, 0, 0, 0, 0, 255]),
                    ],
                    "Filter" => "CCITTFaxDecode",
                    "DecodeParms" => dictionary! {
                        "K" => 1,
                        "Columns" => 8,
                        "BlackIs1" => false,
                    },
                },
                data,
            );
            dictionary! { "XObject" => dictionary! { "Im1" => image } }
        },
        b"/Im1 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let spec = image_spec_by_name(&resources, &images, b"Im1");
    assert_eq!((spec.width, spec.height, spec.components), (8, 3, 3));
    assert_eq!(spec.filter, ImageFilter::Raw);
    assert_eq!(spec.data, expected);
}

#[test]
fn non_device_jbig2_image_decodes_bits_into_indexed_palette() {
    let data = include_bytes!(
        "../../../../../torcular-render/tests/fixtures/jbig2-generic-template0.jbig2"
    );
    let settings = hayro_jbig2::DecodeSettings::default();
    let file = hayro_jbig2::File::new(data, &settings).expect("jbig2 fixture");
    let page = file.page(0).expect("jbig2 page");
    let (width, height) = (page.width(), page.height());
    let embedded = data[13..].to_vec();
    let (document, page_id) = page_document(
        |document| {
            let image = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => i64::from(width),
                    "Height" => i64::from(height),
                    "BitsPerComponent" => 1,
                    "ColorSpace" => vec![
                        Object::Name("Indexed".into()),
                        Object::Name("DeviceRGB".into()),
                        1.into(),
                        Object::string_literal(vec![255, 0, 0, 0, 0, 255]),
                    ],
                    "Filter" => "JBIG2Decode",
                },
                embedded,
            );
            dictionary! { "XObject" => dictionary! { "Im1" => image } }
        },
        b"/Im1 Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let spec = image_spec_by_name(&resources, &images, b"Im1");
    assert_eq!(
        (spec.width, spec.height, spec.components),
        (width, height, 3)
    );
    assert_eq!(spec.filter, ImageFilter::Raw);
    let mut red = 0usize;
    let mut blue = 0usize;
    for pixel in spec.data.chunks_exact(3) {
        if pixel == [255, 0, 0] {
            red += 1;
        } else if pixel == [0, 0, 255] {
            blue += 1;
        } else {
            panic!("unexpected palette pixel {pixel:?}");
        }
    }
    assert!(red > 0 && blue > 0, "fixture must decode both bit states");
}

#[test]
fn smask_on_cmyk_and_resolved_gray_images_converts_to_rgba() {
    let (document, page_id) = page_document(
        |document| {
            let gray_smask = document.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                },
                vec![128],
            ));
            let cmyk = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceCMYK",
                    "BitsPerComponent" => 8,
                    "SMask" => gray_smask,
                },
                vec![0, 0, 0, 255],
            );
            let indexed_smask = document.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => vec![
                        Object::Name("Indexed".into()),
                        Object::Name("DeviceGray".into()),
                        1.into(),
                        Object::string_literal(vec![0, 128]),
                    ],
                    "BitsPerComponent" => 8,
                },
                vec![1],
            ));
            let gray = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "SMask" => indexed_smask,
                },
                vec![10, 20, 30],
            );
            dictionary! { "XObject" => dictionary! { "CMYK" => cmyk, "Gray" => gray } }
        },
        b"/CMYK Do /Gray Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let cmyk = image_spec_by_name(&resources, &images, b"CMYK");
    assert_eq!((cmyk.components, cmyk.filter), (4, ImageFilter::Raw));
    let rgb = torcular_display::cmyk::to_rgb(0, 0, 0, 255);
    assert_eq!(cmyk.data, vec![rgb[0], rgb[1], rgb[2], 128]);
    let gray = image_spec_by_name(&resources, &images, b"Gray");
    assert_eq!((gray.components, gray.filter), (4, ImageFilter::Raw));
    assert_eq!(gray.data, vec![10, 20, 30, 128]);
}

fn mask_spec(data: Vec<u8>) -> ImageSpec {
    ImageSpec {
        width: 2,
        height: 2,
        components: 1,
        filter: ImageFilter::Mask,
        data,
        alpha: None,
    }
}

#[test]
fn image_specs_roundtrip_psvc_psps_and_pspc() {
    let program = compile_program(&parse_ps_program("showpage").expect("parse"));
    let mut vm = Vm::<()>::default();
    vm.push_compiled(Arc::clone(&program));
    vm.define_image(3, mask_spec(vec![255, 0, 0, 255]));
    vm.define_image(
        4,
        ImageSpec {
            width: 1,
            height: 1,
            components: 3,
            filter: ImageFilter::Raw,
            data: vec![1, 2, 3],
            alpha: None,
        },
    );
    vm.define_image(
        5,
        ImageSpec {
            width: 2,
            height: 1,
            components: 3,
            filter: ImageFilter::Dct,
            data: vec![0xff, 0xd8, 0xff, 0xd9],
            alpha: Some(crate::ps_vm::ImageAlphaMask {
                kind: ImageAlphaKind::Coverage {
                    width: 2,
                    height: 1,
                    data: vec![0, 200],
                },
                matte: Some([10.0, 20.0, 30.0]),
            }),
        },
    );
    vm.define_image(
        6,
        ImageSpec {
            width: 2,
            height: 1,
            components: 3,
            filter: ImageFilter::Jpx,
            data: vec![1, 2, 3, 4],
            alpha: Some(crate::ps_vm::ImageAlphaMask {
                kind: ImageAlphaKind::Ranges {
                    bits: 8,
                    components: 3,
                    ranges: vec![0, 10, 20, 30, 40, 50],
                },
                matte: None,
            }),
        },
    );

    let checkpoint_bytes = vm.checkpoint().encode().expect("encode PSVC");
    assert_eq!(&checkpoint_bytes[..4], b"PSVC");
    assert_eq!(
        u32::from_le_bytes([
            checkpoint_bytes[4],
            checkpoint_bytes[5],
            checkpoint_bytes[6],
            checkpoint_bytes[7]
        ]),
        22
    );
    let checkpoint = VmCheckpoint::<()>::decode(&checkpoint_bytes).expect("decode PSVC");
    let mut restored = Vm::<()>::default();
    restored.restore_checkpoint(checkpoint);
    assert_eq!(restored.image_spec(3), vm.image_spec(3));
    assert_eq!(restored.image_spec(4), vm.image_spec(4));
    assert_eq!(restored.image_spec(5), vm.image_spec(5));
    assert_eq!(restored.image_spec(6), vm.image_spec(6));

    let snapshot = vm.page_snapshot().expect("PSPS");
    assert_eq!(&snapshot.as_bytes()[..4], b"PSPS");
    assert_eq!(snapshot.as_bytes()[4], 19);
    let mut restored = Vm::<()>::default();
    restored
        .restore_page_snapshot(&snapshot, Arc::clone(&program))
        .expect("restore PSPS");
    assert_eq!(restored.image_spec(3), vm.image_spec(3));
    assert_eq!(restored.image_spec(4), vm.image_spec(4));
    assert_eq!(restored.image_spec(5), vm.image_spec(5));
    assert_eq!(restored.image_spec(6), vm.image_spec(6));

    let content = PageContent::from_vm(&vm).expect("PSPC full");
    let bytes = content.encode().expect("encode PSPC");
    assert_eq!(&bytes[..4], b"PSPC");
    assert_eq!(bytes[4], 21);
    let decoded = PageContent::decode(&bytes).expect("decode PSPC");
    assert_eq!(decoded.images(), content.images());
    let mut restored = Vm::<()>::default();
    decoded.restore_vm(&mut restored).expect("restore PSPC");
    assert_eq!(restored.image_spec(3), vm.image_spec(3));
    assert_eq!(restored.image_spec(4), vm.image_spec(4));
    assert_eq!(restored.image_spec(5), vm.image_spec(5));
    assert_eq!(restored.image_spec(6), vm.image_spec(6));

    let minimal = PageContent::from_vm_minimal(&vm);
    let bytes = minimal.encode().expect("encode minimal PSPC");
    let decoded = PageContent::decode(&bytes).expect("decode minimal PSPC");
    assert_eq!(decoded.images(), minimal.images());
}

#[test]
fn ps_formats_reject_old_versions_and_unknown_image_filters() {
    let program = compile_program(&parse_ps_program("showpage").expect("parse"));
    let mut vm = Vm::<()>::default();
    vm.push_compiled(Arc::clone(&program));
    vm.define_image(9, mask_spec(vec![0xDE, 0xAD, 0xBE, 0xEF]));

    let checkpoint_bytes = vm.checkpoint().encode().expect("encode PSVC");
    let mut old_checkpoint = checkpoint_bytes.clone();
    old_checkpoint[4..8].copy_from_slice(&19u32.to_le_bytes());
    assert!(VmCheckpoint::<()>::decode(&old_checkpoint).is_err());
    let marker = [1u8, 5, 4, 0, 0, 0, 0xDE, 0xAD, 0xBE, 0xEF];
    let pos = checkpoint_bytes
        .windows(marker.len())
        .position(|window| window == marker)
        .expect("PSVC image payload marker");
    let mut bad_filter = checkpoint_bytes.clone();
    bad_filter[pos + 1] = 6;
    assert!(VmCheckpoint::<()>::decode(&bad_filter).is_err());

    let snapshot = vm.page_snapshot().expect("PSPS");
    let mut old_snapshot = snapshot.as_bytes().to_vec();
    old_snapshot[4] = 16;
    assert!(PageSnapshot::from_bytes(old_snapshot).is_err());
    let snapshot_marker = [9u8, 2, 2, 1, 5, 4, 0, 0, 0, 0xDE, 0xAD, 0xBE, 0xEF];
    let pos = snapshot
        .as_bytes()
        .windows(snapshot_marker.len())
        .position(|window| window == snapshot_marker)
        .expect("PSPS image payload marker");
    let mut bad_snapshot = snapshot.as_bytes().to_vec();
    bad_snapshot[pos + 4] = 6;
    let bad_snapshot = PageSnapshot::from_bytes(bad_snapshot).expect("header still valid");
    assert!(Vm::<()>::default()
        .restore_page_snapshot(&bad_snapshot, Arc::clone(&program))
        .is_err());

    let minimal = PageContent::from_page_program(
        Arc::clone(&program),
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .with_images(vec![(9, mask_spec(vec![0xDE, 0xAD, 0xBE, 0xEF]))]);
    let bytes = minimal.encode().expect("encode PSPC");
    let mut old_content = bytes.clone();
    old_content[4] = 18;
    assert!(PageContent::decode(&old_content).is_err());
    let content_marker = [9u8, 2, 2, 1, 5, 4, 0, 0, 0, 0xDE, 0xAD, 0xBE, 0xEF];
    let pos = bytes
        .windows(content_marker.len())
        .position(|window| window == content_marker)
        .expect("PSPC image payload marker");
    let mut bad_content = bytes;
    bad_content[pos + 4] = 6;
    assert!(PageContent::decode(&bad_content).is_err());
}

#[test]
fn masked_image_lowers_through_pspc_and_runs_show_image() {
    let (document, page_id) = page_document(
        |document| {
            let mask = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ImageMask" => true,
                },
                vec![0b1000_0000],
            );
            dictionary! { "XObject" => dictionary! { "Im1" => mask } }
        },
        b"q 2 0 0 2 10 20 cm /Im1 Do Q",
    );
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("masked page content");
    let spec = &content.images()[0].1;
    assert_eq!(spec.filter, ImageFilter::Mask);
    assert_eq!(spec.data, vec![0, 255]);
    let bytes = content.encode().expect("encode masked content");
    let decoded = PageContent::decode(&bytes).expect("decode masked content");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore masked content");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let show = vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("show_image"))
        .expect("show_image");
    assert_eq!(show.args[0] as u32, content.images()[0].0);
    assert_eq!(show.args[1..7], [2.0, 0.0, 0.0, 2.0, 10.0, 20.0]);
}

fn run_ps_source(source: &str) -> Result<Vm<()>, VmError> {
    let tokens = parse_ps_program(source).expect("parse ps image source");
    let mut vm = Vm::<()>::default();
    vm.push_program(&tokens);
    vm.run()?;
    Ok(vm)
}

fn ps_image_spec(source: &str) -> ImageSpec {
    let vm = run_ps_source(source).expect("ps image source runs");
    assert_eq!(vm.host_commands().len(), 1);
    assert_eq!(vm.host_commands()[0].opcode_name(), Some("show_image"));
    vm.image_spec(1).expect("ps image 1").clone()
}

fn ps_image_error(source: &str) -> VmError {
    let tokens = parse_ps_program(source).expect("parse ps image source");
    let mut vm = Vm::<()>::default();
    vm.push_program(&tokens);
    vm.run().expect_err("ps image source should reject")
}

#[test]
fn ps_image_dictionary_stencils_bit_depths_and_decode_match_pdf() {
    let mask = ps_image_spec("<< /Width 5 /Height 1 /ImageMask true /DataSource <A8> >> image");
    assert_eq!(mask.filter, ImageFilter::Mask);
    assert_eq!((mask.width, mask.height, mask.components), (5, 1, 1));
    assert_eq!(mask.data, vec![0, 255, 0, 255, 0]);
    let inverted = ps_image_spec(
        "<< /Width 5 /Height 1 /ImageMask true /Decode [1 0] /DataSource <A8> >> image",
    );
    assert_eq!(inverted.filter, ImageFilter::Mask);
    assert_eq!(inverted.data, vec![255, 0, 255, 0, 255]);

    let rgb2 = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 2 /ColorSpace /DeviceRGB /DataSource <1BC0> >> image",
    );
    assert_eq!((rgb2.components, rgb2.filter), (3, ImageFilter::Raw));
    assert_eq!(rgb2.data, vec![0, 85, 170, 255, 255, 0]);
    let gray4 = ps_image_spec(
        "<< /Width 3 /Height 1 /BitsPerComponent 4 /ColorSpace /DeviceGray /DataSource <01F0> >> image",
    );
    assert_eq!(gray4.data, vec![0, 17, 255]);
    let shifted = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 4 /ColorSpace /DeviceGray /Decode [0.5 1] /DataSource <0F> >> image",
    );
    assert_eq!(shifted.data, vec![128, 255]);
    let inverted8 = ps_image_spec(
        "<< /Width 3 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray /Decode [1 0] /DataSource <0080FF> >> image",
    );
    assert_eq!(inverted8.data, vec![255, 127, 0]);
    let rgb16 = ps_image_spec(
        "<< /Width 1 /Height 1 /BitsPerComponent 16 /ColorSpace /DeviceRGB /DataSource <00008000FFFF> >> image",
    );
    assert_eq!(rgb16.data, vec![0, 128, 255]);

    let inline_mask = inline_image_spec(
        &Stream::new(
            dictionary! {
                "Width" => 5,
                "Height" => 1,
                "ImageMask" => true,
            },
            vec![0xA8],
        ),
        &|_| None,
    )
    .expect("inline mask");
    assert_eq!(inline_mask, mask);
    let inline_shifted = inline_image_spec(
        &Stream::new(
            dictionary! {
                "Width" => 2,
                "Height" => 1,
                "BitsPerComponent" => 4,
                "ColorSpace" => "DeviceGray",
                "Decode" => vec![0.5.into(), 1.into()],
            },
            vec![0x0F],
        ),
        &|_| None,
    )
    .expect("inline shifted");
    assert_eq!(inline_shifted, shifted);
}

#[test]
fn ps_image_dictionary_non_device_colour_spaces_convert() {
    let indexed = ps_image_spec(
        "<< /Width 3 /Height 1 /BitsPerComponent 4 \
            /ColorSpace [/Indexed /DeviceRGB 2 <FF000000FF000000FF>] \
            /DataSource <0120> >> image",
    );
    assert_eq!((indexed.components, indexed.filter), (3, ImageFilter::Raw));
    assert_eq!(indexed.data, vec![255, 0, 0, 0, 255, 0, 0, 0, 255]);

    let lab = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 4 \
            /ColorSpace [/Lab << /WhitePoint [0.9505 1 1.089] /Range [-100 100 -100 100] >>] \
            /DataSource <FFF000> >> image",
    );
    let mut expected = Vec::new();
    expected.extend_from_slice(&lab_bytes([100.0, 127.0, 127.0]));
    expected.extend_from_slice(&lab_bytes([0.0, -128.0, -128.0]));
    assert_eq!(lab.components, 3);
    assert_eq!(lab.data, expected);

    let separation = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 4 \
            /ColorSpace [/Separation /Spot /DeviceRGB << /FunctionType 2 /Domain [0 1] \
            /C0 [0 0 0] /C1 [1 0 0] /N 1 >>] /DataSource <0F> >> image",
    );
    assert_eq!(separation.components, 3);
    assert_eq!(separation.data, vec![0, 0, 0, 255, 0, 0]);

    let device_n = ps_image_spec(
        "<< /Width 3 /Height 1 /BitsPerComponent 2 \
            /ColorSpace [/DeviceN [/A /B] /DeviceRGB << /FunctionType 2 /Domain [0 1] \
            /C0 [0 0 0] /C1 [0 1 0] /N 1 >>] /DataSource <3C30> >> image",
    );
    assert_eq!(device_n.components, 3);
    assert_eq!(device_n.data, vec![0, 0, 0, 0, 255, 0, 0, 0, 0]);

    let cmyk = ps_image_spec(
        "<< /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceCMYK \
            /DataSource <0000FF00> >> image",
    );
    assert_eq!(cmyk.components, 4);
    assert_eq!(cmyk.data, vec![0, 0, 255, 0]);

    let inline_indexed = inline_image_spec(
        &Stream::new(
            dictionary! {
                "Width" => 3,
                "Height" => 1,
                "BitsPerComponent" => 4,
                "ColorSpace" => Object::Array(vec![
                    Object::Name("Indexed".into()),
                    Object::Name("DeviceRGB".into()),
                    Object::Integer(2),
                    Object::string_literal(vec![255, 0, 0, 0, 255, 0, 0, 0, 255]),
                ]),
            },
            vec![0x01, 0x20],
        ),
        &|_| None,
    )
    .expect("inline indexed");
    assert_eq!(inline_indexed, indexed);
}

#[test]
fn ps_image_dictionary_smask_masks_and_matte_reduce_to_rgba() {
    let smask = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /DataSource <0A141E28323C> \
            /SMask << /Width 2 /Height 1 /DataSource <00FF> >> >> image",
    );
    assert_eq!((smask.components, smask.filter), (4, ImageFilter::Raw));
    assert_eq!(smask.data, vec![10, 20, 30, 0, 40, 50, 60, 255]);

    let keyed = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /DataSource <0A141E28323C> /Mask [10 10 20 20 30 30] >> image",
    );
    assert_eq!(keyed.components, 4);
    assert_eq!(keyed.data, vec![10, 20, 30, 0, 40, 50, 60, 255]);
    let inline_keyed = inline_image_spec(
        &Stream::new(
            dictionary! {
                "Width" => 2,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
                "Mask" => vec![
                    10.into(),
                    10.into(),
                    20.into(),
                    20.into(),
                    30.into(),
                    30.into()
                ],
            },
            vec![10, 20, 30, 40, 50, 60],
        ),
        &|_| None,
    )
    .expect("inline keyed mask");
    assert_eq!(inline_keyed, keyed);

    let decoded_mask = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray \
            /Decode [1 0] /DataSource <00FF> /Mask [0 0] >> image",
    );
    assert_eq!(decoded_mask.data, vec![255, 255, 255, 0, 0, 0, 0, 255]);
    let indexed_mask = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 8 \
            /ColorSpace [/Indexed /DeviceRGB 1 <FF000000FF00>] \
            /DataSource <0001> /Mask [0 0] >> image",
    );
    assert_eq!(indexed_mask.data, vec![255, 0, 0, 0, 0, 255, 0, 255]);

    let stencil = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /DataSource <0A141E28323C> /Mask << /Width 2 /Height 1 /DataSource <80> >> >> image",
    );
    assert_eq!(stencil.components, 4);
    assert_eq!(stencil.data, vec![10, 20, 30, 0, 40, 50, 60, 255]);

    let string_stencil = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /DataSource <0A141E28323C> /Mask <80> >> image",
    );
    assert_eq!(string_stencil, stencil);

    let matte = ps_image_spec(
        "<< /Width 2 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /DataSource <404040404040> \
            /SMask << /Width 2 /Height 1 /DataSource <00FF> /Matte [0.5 0.5 0.5] >> >> image",
    );
    assert_eq!(
        matte.data,
        vec![255, 255, 255, 0, 64, 64, 64, 255],
        "alpha zero becomes white and alpha 255 keeps the matte-corrected colour"
    );
    let partial = ps_image_spec(
        "<< /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /DataSource <404040> /Matte [0.5 0.5 0.5] \
            /SMask << /DataSource <80> >> >> image",
    );
    assert_eq!(partial.data, vec![1, 1, 1, 128]);

    let cmyk = ps_image_spec(
        "<< /Width 1 /Height 1 /ColorSpace /DeviceCMYK /DataSource <000000FF> \
            /SMask << /DataSource <80> >> >> image",
    );
    let rgb = torcular_display::cmyk::to_rgb(0, 0, 0, 255);
    assert_eq!(cmyk.data, vec![rgb[0], rgb[1], rgb[2], 128]);

    let indexed_gray = ps_image_spec(
        "<< /Width 1 /Height 1 /ColorSpace /DeviceRGB /DataSource <0A141E> \
            /SMask << /ColorSpace [/Indexed /DeviceGray 1 <0040>] /DataSource <01> >> >> image",
    );
    assert_eq!(indexed_gray.data, vec![10, 20, 30, 64]);
}

#[test]
fn ps_image_dictionary_uses_rasterizer_for_codec_masked_non_device_images() {
    let source = "<< /Width 2 /Height 2 /BitsPerComponent 8 \
        /ColorSpace [/Indexed /DeviceRGB 1 <000000FFFFFF>] /Filter /DCTDecode \
        /DataSource <FFD8FFD9> \
        /SMask << /Width 1 /Height 1 /DataSource <80> >> >> image";
    let rgba: Vec<u8> = (1..=16).collect();
    let mut vm = Vm::<()>::default();
    vm.set_image_decoder(crate::ps_vm::image_rasterizer_decoder(Arc::new(
        FakeRasterizer {
            result: Some((2, 2, rgba.clone())),
        },
    )));
    let tokens = parse_ps_program(source).expect("parse masked codec image");
    vm.push_program(&tokens);
    assert_eq!(
        vm.run().expect("rasterized ps image"),
        RunOutcome::Completed
    );
    let spec = vm.image_spec(1).expect("image 1");
    assert_eq!((spec.width, spec.height, spec.components), (2, 2, 4));
    assert_eq!(spec.filter, ImageFilter::Raw);
    assert_eq!(spec.data, rgba);
    assert_eq!(vm.host_commands()[0].opcode_name(), Some("show_image"));

    let mut plain = Vm::<()>::default();
    plain.push_program(&tokens);
    assert!(plain.run().is_err(), "no rasterizer keeps the codec gap");
}

#[test]
fn ps_image_dictionary_codec_masks_become_alpha_metadata() {
    let cmyk_matte = ps_image_spec(
        "<< /Width 1 /Height 1 /ColorSpace /DeviceCMYK /DataSource <00000000> \
            /SMask << /DataSource <80> /Matte [0.5 0.5 0.5 0.5] >> >> image",
    );
    assert_eq!(cmyk_matte.components, 4);
    assert_eq!(cmyk_matte.data[3], 128);
    assert!(cmyk_matte.alpha.is_none());

    let masked_codec = ps_image_spec(
        "<< /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 \
            /Filter /DCTDecode \
            /SMask << /DataSource <80> /Matte [0.5 0.5 0.5] >> \
            /DataSource <FFD8FFD9> >> image",
    );
    assert_eq!(masked_codec.filter, ImageFilter::Dct);
    assert_eq!(masked_codec.data, vec![0xFF, 0xD8, 0xFF, 0xD9]);
    let alpha = masked_codec.alpha.expect("codec SMask metadata");
    assert_eq!(
        alpha.kind,
        ImageAlphaKind::Coverage {
            width: 1,
            height: 1,
            data: vec![128],
        }
    );
    assert_eq!(alpha.matte, Some([127.5, 127.5, 127.5]));

    let error = ps_image_error(
        "<< /Width 1 /Height 1 /ColorSpace [/Indexed /DeviceRGB 0 <000000>] \
            /BitsPerComponent 1 /DataSource <80> /Filter /DCTDecode >> image",
    );
    assert!(error.to_string().contains("DCT"), "{error}");

    let dct = ps_image_spec(
        "<< /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /Filter /DCTDecode /DataSource <FFD8FFD9> >> image",
    );
    assert_eq!(dct.filter, ImageFilter::Dct);
    assert_eq!(dct.components, 3);
    assert_eq!(dct.data, vec![0xFF, 0xD8, 0xFF, 0xD9]);
    assert!(dct.alpha.is_none());

    let chained = ps_image_spec(
        "<< /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /Filter [/ASCII85Decode /DCTDecode] /DataSource <FFD8FFD9> >> image",
    );
    assert_eq!(chained.filter, ImageFilter::Dct);
    assert_eq!(chained.data, vec![0xFF, 0xD8, 0xFF, 0xD9]);

    let masked_codec = ps_image_spec(
        "<< /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /Filter /DCTDecode /Mask [0 0 0 0 0 0] /DataSource <FFD8FFD9> >> image",
    );
    assert_eq!(
        masked_codec.alpha.expect("codec /Mask metadata").kind,
        ImageAlphaKind::Ranges {
            bits: 8,
            components: 3,
            ranges: vec![0, 0, 0, 0, 0, 0],
        }
    );
}

#[test]
fn xobject_mask_arrays_stencils_smask_precedence_and_matte() {
    let (document, page_id) = page_document(
        |document| {
            let mask_stream = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ImageMask" => true,
                },
                vec![0x80],
            );
            let smask_stream = document.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "BitsPerComponent" => 8,
                    "ColorSpace" => "DeviceGray",
                    "Matte" => vec![0.5.into(), 0.5.into(), 0.5.into()],
                },
                vec![128],
            ));
            let keyed = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "Mask" => vec![
                        10.into(), 10.into(), 20.into(), 20.into(), 30.into(), 30.into()
                    ],
                },
                vec![10, 20, 30, 40, 50, 60],
            );
            let stencil = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 2,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "Mask" => mask_stream,
                },
                vec![10, 20, 30, 40, 50, 60],
            );
            let matte = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "SMask" => smask_stream,
                },
                vec![64, 64, 64],
            );
            let plain_smask = document.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "BitsPerComponent" => 8,
                    "ColorSpace" => "DeviceGray",
                },
                vec![255],
            ));
            let smask_wins = image_resource_entry(
                document,
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "Mask" => vec![10.into(), 10.into(), 20.into(), 20.into(), 30.into(), 30.into()],
                    "SMask" => plain_smask,
                },
                vec![10, 20, 30],
            );
            dictionary! {
                "XObject" => dictionary! {
                    "Keyed" => keyed,
                    "Stencil" => stencil,
                    "Matte" => matte,
                    "Wins" => smask_wins,
                }
            }
        },
        b"/Keyed Do /Stencil Do /Matte Do /Wins Do",
    );
    let (resources, _, images) = build_page_resources(&document, page_id);
    let keyed = image_spec_by_name(&resources, &images, b"Keyed");
    assert_eq!(keyed.components, 4);
    assert_eq!(keyed.data, vec![10, 20, 30, 0, 40, 50, 60, 255]);
    let stencil = image_spec_by_name(&resources, &images, b"Stencil");
    assert_eq!(stencil.components, 4);
    assert_eq!(stencil.data, vec![10, 20, 30, 0, 40, 50, 60, 255]);
    let matte = image_spec_by_name(&resources, &images, b"Matte");
    assert_eq!(matte.components, 4);
    assert_eq!(matte.data, vec![1, 1, 1, 128]);
    let wins = image_spec_by_name(&resources, &images, b"Wins");
    assert_eq!(wins.components, 4);
    assert_eq!(wins.data, vec![10, 20, 30, 255]);
}

#[test]
fn ps_image_results_roundtrip_all_snapshot_formats() {
    let source = "<< /Width 2 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB \
            /DataSource <0A141E28323C> /Mask [10 10 20 20 30 30] >> image";
    let program = compile_program(&parse_ps_program(source).expect("parse ps image"));
    let mut vm = Vm::<()>::default();
    vm.push_compiled(Arc::clone(&program));
    assert_eq!(vm.run().expect("run ps image"), RunOutcome::Completed);
    let snapshot = vm.page_snapshot().expect("psps");
    assert_eq!(&snapshot.as_bytes()[..4], b"PSPS");
    assert_eq!(snapshot.as_bytes()[4], 19);
    let mut restored = Vm::<()>::default();
    restored
        .restore_page_snapshot(&snapshot, Arc::clone(&program))
        .expect("restore psps");
    assert_eq!(restored.image_spec(1), vm.image_spec(1));

    let checkpoint = vm.checkpoint();
    let bytes = checkpoint.encode().expect("psvc");
    assert_eq!(&bytes[..4], b"PSVC");
    assert_eq!(
        u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        22
    );
    let decoded = VmCheckpoint::<()>::decode(&bytes).expect("decode psvc");
    let mut restored = Vm::<()>::default();
    restored.restore_checkpoint(decoded);
    assert_eq!(restored.image_spec(1), vm.image_spec(1));

    let content = PageContent::from_vm(&vm).expect("pspc");
    let bytes = content.encode().expect("encode pspc");
    assert_eq!(bytes[4], 21);
    let decoded = PageContent::decode(&bytes).expect("decode pspc");
    let mut restored = Vm::<()>::default();
    decoded.restore_vm(&mut restored).expect("restore pspc");
    assert_eq!(restored.image_spec(1), vm.image_spec(1));
}
