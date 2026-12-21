    use super::tests::{find_image, page_with_resources, rendered_pixel_at};
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    fn bad_profile(doc: &mut Document) -> Object {
        Object::Reference(doc.add_object(Stream::new(
            dictionary! { "N" => 4 },
            b"not a profile".to_vec(),
        )))
    }

    #[test]
    fn an_unreadable_profile_uses_the_alternate_space() {
        // ISO 32000-1 Table 67: /Alternate is what a reader that cannot use
        // the profile falls back to.
        let mut doc = Document::new();
        let profile = bad_profile(&mut doc);
        let space = parse_color_space(
            &doc,
            &Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                profile,
                Object::Name(b"DeviceCMYK".to_vec().into()),
            ]),
        );
        assert!(matches!(space, Some(PdfColorSpace::Cmyk { icc: None })));
    }

    #[test]
    fn an_image_without_a_color_space_uses_the_embedded_profile() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-render/tests/fixtures/embedded-icc-gray.jpg"
        );
        let Ok(data) = std::fs::read(path) else {
            return;
        };
        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 4,
                "Height" => 4,
                "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
            },
            data,
        );
        let doc = Document::new();
        let image = image_data(&doc, &stream, &DefaultColorSpaces::default(), None).expect("image");
        assert_eq!(image.color_space, ImageColorSpace::Gray);
        assert!(matches!(image.icc.as_deref(), Some(IccProfile::Gray(_))));
    }

    #[test]
    fn a_jpx_image_without_a_color_space_uses_the_colr_profile() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-render/tests/fixtures/embedded-icc-gray.jp2"
        );
        let Ok(data) = std::fs::read(path) else {
            return;
        };
        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 4,
                "Height" => 4,
                "BitsPerComponent" => 8,
                "Filter" => "JPXDecode",
            },
            data,
        );
        let doc = Document::new();
        let image = image_data(&doc, &stream, &DefaultColorSpaces::default(), None).expect("image");
        assert_eq!(image.color_space, ImageColorSpace::Gray);
        assert!(matches!(image.icc.as_deref(), Some(IccProfile::Gray(_))));
    }


    #[test]
    fn a_jpx_image_without_a_color_space_or_profile_uses_the_codestream() {
        // ISO 32000-1 Table 89 makes /ColorSpace optional for JPX; without
        // one the codestream's colr box (or its component count) decides.
        for (name, expected) in [
            ("jpx-gray.jp2", ImageColorSpace::Gray),
            ("jpx-rgb.jp2", ImageColorSpace::Rgb),
        ] {
            let path = format!(
                "{}/../torcular-render/tests/fixtures/{name}",
                env!("CARGO_MANIFEST_DIR")
            );
            let Ok(data) = std::fs::read(path) else {
                continue;
            };
            let stream = Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 4,
                    "Height" => 4,
                    "BitsPerComponent" => 8,
                    "Filter" => "JPXDecode",
                },
                data,
            );
            let doc = Document::new();
            let image =
                image_data(&doc, &stream, &DefaultColorSpaces::default(), None).expect("image");
            assert_eq!(image.color_space, expected, "{name}");
            assert!(image.icc.is_none(), "{name} has no embedded profile");
        }
    }

    #[test]
    fn output_intents_define_device_colours() {
        // Acrobat uses the output intent as the definition of DeviceCMYK when
        // no /DefaultCMYK does (ISO 32000-1 14.11.5 describes the intended
        // output condition).  pdfium ignores it; we follow Acrobat.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 1 0 0 k 0 0 100 100 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OutputIntents" => vec![Object::Dictionary(dictionary! {
                "Type" => "OutputIntent",
                "S" => "GTS_PDFX",
                "DestOutputProfile" => Object::Reference(profile_id),
            })],
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let fill = list
            .ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Path {
                    fill: Some(fill), ..
                } => Some(*fill),
                _ => None,
            })
            .expect("a filled path");
        let want = transform.apply([0, 255, 0, 0]);
        assert_eq!(
            &fill[..3],
            &[
                f32::from(want[0]) / 255.0,
                f32::from(want[1]) / 255.0,
                f32::from(want[2]) / 255.0,
            ]
        );
    }

    #[test]
    fn a_calrgb_image_carries_its_parametric_shaper() {
        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => vec![
                    Object::Name(b"CalRGB".to_vec().into()),
                    Object::Dictionary(dictionary! {}),
                ],
            },
            vec![255u8, 0, 0],
        );
        let doc = Document::new();
        let image = image_data(&doc, &stream, &DefaultColorSpaces::default(), None).expect("image");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert!(matches!(
            image.icc.as_deref(),
            Some(IccProfile::CalRgb(_))
        ));
    }

    #[test]
    fn a_device_rgb_image_under_a_lab_default_is_decoded_as_lab() {
        let mut doc = Document::new();
        let resource = dictionary! {
            "ColorSpace" => dictionary! {
                "DefaultRGB" => vec![
                    Object::Name(b"Lab".to_vec().into()),
                    Object::Dictionary(dictionary! {}),
                ],
            },
        };
        let mut spaces = BTreeMap::new();
        let mut defaults = DefaultColorSpaces::default();
        extend_color_spaces(&doc, &resource, &mut spaces, &mut defaults);
        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![255u8, 128, 128],
        );
        let image = image_data(&doc, &stream, &defaults, None).expect("image");
        assert!(image.lab);
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
    }

    #[test]
    fn a_device_image_uses_the_resource_default_space() {
        // ISO 32000-1 8.6.5.6: a DeviceCMYK image name in a resource scope
        // whose /DefaultCMYK is an /ICCBased space decodes through that
        // profile; pdfium does the same for images (cpdf_dib.cpp:375-378).
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let resource = dictionary! {
            "ColorSpace" => dictionary! {
                "DefaultCMYK" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
        };
        let mut spaces = BTreeMap::new();
        let mut defaults = DefaultColorSpaces::default();
        extend_color_spaces(&doc, &resource, &mut spaces, &mut defaults);

        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceCMYK",
            },
            vec![0, 0, 0, 255],
        );
        let image = image_data(&doc, &stream, &defaults, None).expect("image");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(matches!(
            image.icc.as_deref(),
            Some(IccProfile::Cmyk(_))
        ));
    }


    #[test]
    fn an_indexed_device_cmyk_palette_uses_the_default_profile() {
        // ISO 32000-1 8.6.5.6: the Indexed base space is a colour space of
        // its own, so its DeviceCMYK name resolves through the scope's
        // /DefaultCMYK.  The palette bytes are then converted by the profile.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let resource = dictionary! {
            "ColorSpace" => dictionary! {
                "DefaultCMYK" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
        };
        let mut spaces = BTreeMap::new();
        let mut defaults = DefaultColorSpaces::default();
        extend_color_spaces(&doc, &resource, &mut spaces, &mut defaults);

        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => Object::Array(vec![
                    Object::Name(b"Indexed".to_vec().into()),
                    Object::Name(b"DeviceCMYK".to_vec().into()),
                    Object::Integer(1),
                    Object::String(
                        vec![0u8, 0, 0, 0, 128, 128, 128, 0].into(),
                        torcular_syntax::lopdf::StringFormat::Literal,
                    ),
                ]),
            },
            vec![0, 1],
        );
        let image = image_data(&doc, &stream, &defaults, None).expect("image");
        assert!(matches!(
            image.cmyk_palette_icc.as_deref(),
            Some(IccProfile::Cmyk(_))
        ));
        let palette = image.palette.as_deref().expect("rgb palette");
        // Parse-time conversion is intent 0 with BPC explicitly off; the
        // paint-time palette re-applies the profile under the state policy.
        assert_eq!(palette[0], transform.apply_with_options([0, 0, 0, 0], 0, false));
        assert_eq!(
            palette[1],
            transform.apply_with_options([128, 128, 128, 0], 0, false)
        );
    }

    /// An /Indexed image whose base is an ICC RGB profile keeps the source
    /// components so the renderer can re-convert the palette per intent/BPC.
    #[test]
    fn an_indexed_icc_rgb_palette_keeps_its_source_components() {
        let Ok(profile) = std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_rgb.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 3 }, profile));
        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => Object::Array(vec![
                    Object::Name(b"Indexed".to_vec().into()),
                    Object::Array(vec![
                        Object::Name(b"ICCBased".to_vec().into()),
                        Object::Reference(profile_id),
                    ]),
                    Object::Integer(1),
                    Object::String(
                        vec![255u8, 0, 0, 0, 255, 0].into(),
                        torcular_syntax::lopdf::StringFormat::Literal,
                    ),
                ]),
            },
            vec![0, 1],
        );
        let defaults = DefaultColorSpaces::default();
        let image = image_data(&doc, &stream, &defaults, None).expect("image");
        let icc = image.palette_icc.as_deref().expect("palette profile");
        assert!(matches!(icc, IccProfile::Rgb(_)), "{:?}", image.palette_icc);
        let source = image.palette_src.as_deref().expect("palette source");
        assert_eq!(source.as_slice(), &[[255, 0, 0, 0], [0, 255, 0, 0]]);
        let want = icc
            .convert_components(&[1.0, 0.0, 0.0, 0.0], 0, Bpc::Off)
            .expect("convert");
        let baked = image.palette.as_deref().expect("baked palette")[0];
        assert_eq!(
            baked,
            [
                (want[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (want[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (want[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            ]
        );
    }

    /// A v2 RGB LUT profile whose A2B0 ramps the PCS L* with the first
    /// channel and whose A2B1 is its inverse, so perceptual and relative
    /// disagree.  The ghostscript profiles on disk are matrix/TRC (the
    /// intent does not change them), so this mirrors the render crate's
    /// fixture.
    fn rgb_lut_profile() -> Vec<u8> {
        fn fixed(value: f32) -> [u8; 4] {
            ((value * 65536.0).round() as i32).to_be_bytes()
        }
        fn mft1(clut: &[u8]) -> Vec<u8> {
            let mut tag = Vec::new();
            tag.extend_from_slice(b"mft1");
            tag.extend_from_slice(&[0u8; 4]);
            tag.extend_from_slice(&[3, 3, 2, 0]);
            for index in 0..9 {
                tag.extend_from_slice(&fixed(if index % 4 == 0 { 1.0 } else { 0.0 }));
            }
            for _ in 0..3 {
                for value in 0..=255u8 {
                    tag.push(value);
                }
            }
            tag.extend_from_slice(clut);
            for _ in 0..3 {
                for value in 0..=255u8 {
                    tag.push(value);
                }
            }
            tag
        }
        let mut clut = Vec::new();
        let mut relative = Vec::new();
        for cell in 0..8usize {
            let level = ((cell / 4) * 255) as u8;
            clut.extend_from_slice(&[level, 128, 128]);
            relative.extend_from_slice(&[255 - level, 128, 128]);
        }
        let mut white = Vec::new();
        white.extend_from_slice(b"XYZ ");
        white.extend_from_slice(&[0u8; 4]);
        for value in [0.9505f32, 1.0, 1.089] {
            white.extend_from_slice(&fixed(value));
        }
        let tags: [(&[u8; 4], Vec<u8>); 3] = [
            (b"wtpt", white),
            (b"A2B0", mft1(&clut)),
            (b"A2B1", mft1(&relative)),
        ];
        let mut data = vec![0u8; 132];
        data[8..12].copy_from_slice(&0x0210_0000u32.to_be_bytes());
        data[12..16].copy_from_slice(b"mntr");
        data[16..20].copy_from_slice(b"RGB ");
        data[20..24].copy_from_slice(b"Lab ");
        data[36..40].copy_from_slice(b"acsp");
        data[128..132].copy_from_slice(&(tags.len() as u32).to_be_bytes());
        let base = 132 + tags.len() * 12;
        data.resize(base, 0);
        let mut blob = Vec::new();
        for (index, (signature, tag)) in tags.iter().enumerate() {
            let entry = 132 + index * 12;
            let offset = base + blob.len();
            data[entry..entry + 4].copy_from_slice(*signature);
            data[entry + 4..entry + 8].copy_from_slice(&(offset as u32).to_be_bytes());
            data[entry + 8..entry + 12].copy_from_slice(&(tag.len() as u32).to_be_bytes());
            blob.extend_from_slice(tag);
            while blob.len() % 4 != 0 {
                blob.push(0);
            }
        }
        data.extend_from_slice(&blob);
        let size = (data.len() as u32).to_be_bytes();
        data[0..4].copy_from_slice(&size);
        data
    }

    /// A one-component /Separation array with the given /Alternate space and
    /// a tint transform that ramps its first channel from 0 to 1.
    fn separation_space(alternate: Object) -> Object {
        let tint = Object::Dictionary(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![0.into(), 0.into(), 0.into()],
            "C1" => vec![1.into(), 0.into(), 0.into()],
            "N" => Object::Integer(1),
        });
        Object::Array(vec![
            Object::Name(b"Separation".to_vec().into()),
            Object::Name(b"Spot".to_vec().into()),
            alternate,
            tint,
        ])
    }

    fn rgb_bytes(rgba: [f32; 4]) -> [u8; 3] {
        [
            (rgba[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (rgba[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (rgba[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        ]
    }

    fn icc_based_space(profile_id: ObjectId) -> Object {
        Object::Array(vec![
            Object::Name(b"ICCBased".to_vec().into()),
            Object::Reference(profile_id),
        ])
    }

    /// A /Separation image over an ICC RGB alternate bakes its 256-tint ramp
    /// at parse time (intent 0, BPC off) but keeps the transformed device
    /// components, so the renderer re-converts the selected entry under the
    /// paint-time intent.  The two halves of the page therefore differ.
    #[test]
    fn a_separation_icc_rgb_alternate_reconverts_the_ramp_per_intent() {
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 3 }, rgb_lut_profile()));
        let space = separation_space(icc_based_space(profile_id));
        let image_dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 1,
            "Height" => 1,
            "BitsPerComponent" => 8,
            "ColorSpace" => space.clone(),
        };
        let parsed = image_data(
            &doc,
            &Stream::new(image_dict.clone(), vec![128]),
            &DefaultColorSpaces::default(),
            None,
        )
        .expect("image");
        let icc = parsed.palette_icc.as_deref().expect("palette profile");
        assert!(
            matches!(icc, IccProfile::Rgb(_)),
            "{:?}",
            parsed.palette_icc
        );
        let source = parsed.palette_src.as_deref().expect("palette source");
        assert_eq!(source.len(), 256);
        // The tint transform feeds the alternate; the source is the tint's
        // device components, not the baked RGB.
        assert_eq!(source[128], [128, 0, 0, 0]);
        let baked = parsed.palette.as_deref().expect("baked palette")[128];
        let want = icc
            .convert_components(&[128.0 / 255.0, 0.0, 0.0, 0.0], 0, Bpc::Off)
            .expect("convert");
        assert_eq!(baked, rgb_bytes(want));

        let image_id = doc.add_object(Stream::new(image_dict, vec![128]));
        let (doc, page_id) = page_with_resources(
            doc,
            dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q /RelativeColorimetric ri q 100 0 0 100 100 0 cm /Im1 Do Q"
                .to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let mut images = list.ops.iter().filter_map(|op| match op {
            DrawOp::Image {
                image, intent, bpc, ..
            } => Some((image, *intent, *bpc)),
            _ => None,
        });
        let (left_image, left_intent, left_bpc) = images.next().expect("left image");
        let (right_image, right_intent, right_bpc) = images.next().expect("right image");
        assert_eq!((left_intent, right_intent), (0, 1));
        let expected = |image: &ImageData, intent: u8, bpc: Option<bool>| {
            let entry = image.palette_src.as_deref().expect("palette source")[128];
            let components = [
                f32::from(entry[0]) / 255.0,
                f32::from(entry[1]) / 255.0,
                f32::from(entry[2]) / 255.0,
                f32::from(entry[3]) / 255.0,
            ];
            let icc = image.palette_icc.as_deref().expect("palette profile");
            rgb_bytes(
                icc.convert_components(&components, intent, Bpc::from(bpc))
                    .expect("convert"),
            )
        };
        let left_want = expected(left_image, left_intent, left_bpc);
        let right_want = expected(right_image, right_intent, right_bpc);
        assert_ne!(left_want, right_want, "the inverse A2B1 ramp must differ");
        let left = rendered_pixel_at(&list, 200.0, 200.0, 50, 150);
        let right = rendered_pixel_at(&list, 200.0, 200.0, 150, 150);
        assert_eq!(&left[..3], &left_want[..], "{left:?}");
        assert_eq!(&right[..3], &right_want[..], "{right:?}");
    }

    /// The inline reader fills the same palette source fields as the XObject
    /// path for a named /Separation with an ICC RGB alternate.
    #[test]
    fn an_inline_separation_icc_rgb_alternate_keeps_its_source_components() {
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 3 }, rgb_lut_profile()));
        let resource = dictionary! {
            "ColorSpace" => dictionary! {
                "CS2" => separation_space(icc_based_space(profile_id)),
            },
        };
        let (doc, page_id) = page_with_resources(
            doc,
            resource,
            b"q 20 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS2 ID \x80 EI Q".to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert!(
            matches!(image.palette_icc.as_deref(), Some(IccProfile::Rgb(_))),
            "{:?}",
            image.palette_icc
        );
        let source = image.palette_src.as_deref().expect("palette source");
        assert_eq!(source.len(), 256);
        assert_eq!(source[128], [128, 0, 0, 0]);
        let baked = image.palette.as_deref().expect("baked palette")[128];
        let want = image
            .palette_icc
            .as_deref()
            .and_then(|icc| icc.convert_components(&[128.0 / 255.0, 0.0, 0.0, 0.0], 0, Bpc::Off))
            .expect("convert");
        assert_eq!(baked, rgb_bytes(want));
    }

    /// A /Separation over a device alternate has no profile behind the ramp,
    /// so the baked entries stay final and the page intent changes nothing.
    #[test]
    fn a_separation_with_a_device_alternate_keeps_the_baked_ramp() {
        let mut doc = Document::new();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => separation_space(Object::Name(b"DeviceRGB".to_vec().into())),
            },
            vec![128],
        ));
        let (doc, page_id) = page_with_resources(
            doc,
            dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q /RelativeColorimetric ri q 100 0 0 100 100 0 cm /Im1 Do Q"
                .to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let image = find_image(&list.ops).expect("image op");
        assert!(image.palette_icc.is_none(), "{:?}", image.palette_icc);
        assert!(image.palette_src.is_none());
        let baked = image.palette.as_deref().expect("palette")[128];
        let left = rendered_pixel_at(&list, 200.0, 200.0, 50, 150);
        let right = rendered_pixel_at(&list, 200.0, 200.0, 150, 150);
        assert_eq!(&left[..3], &baked[..], "{left:?}");
        assert_eq!(&right[..3], &baked[..], "{right:?}");
    }

    #[test]
    fn a_separation_cmyk_alternate_uses_the_default_profile() {
        // The tint transform feeds the /Alternate space; a DeviceCMYK
        // alternate resolves through /DefaultCMYK like a direct device name.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let tint_id = doc.add_object(Stream::new(
            dictionary! {
                "FunctionType" => 4,
                "Domain" => vec![0.into(), 1.into()],
                "Range" => vec![
                    0.into(), 1.into(), 0.into(), 1.into(),
                    0.into(), 1.into(), 0.into(), 1.into(),
                ],
            },
            b"{ dup dup dup }".to_vec(),
        ));
        let resource = dictionary! {
            "ColorSpace" => dictionary! {
                "DefaultCMYK" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
        };
        let mut spaces = BTreeMap::new();
        let mut defaults = DefaultColorSpaces::default();
        extend_color_spaces(&doc, &resource, &mut spaces, &mut defaults);

        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => Object::Array(vec![
                    Object::Name(b"Separation".to_vec().into()),
                    Object::Name(b"Spot".to_vec().into()),
                    Object::Name(b"DeviceCMYK".to_vec().into()),
                    Object::Reference(tint_id),
                ]),
            },
            vec![128],
        );
        let image = image_data(&doc, &stream, &defaults, None).expect("image");
        // A CMYK alternate builds the ink-pass palette from the tint
        // transform's device components and keeps its profile for the link;
        // the RGB hook stays off, so the baked ramp is the no-ink fallback.
        assert!(image.palette_icc.is_none(), "{:?}", image.palette_icc);
        assert!(image.palette_src.is_none());
        let cmyk = image.cmyk_palette.as_deref().expect("cmyk palette");
        assert_eq!(cmyk.len(), 256);
        assert_eq!(cmyk[128], [128, 128, 128, 128]);
        assert!(matches!(
            image.cmyk_palette_icc.as_deref(),
            Some(IccProfile::Cmyk(_))
        ));
        let palette = image.palette.as_deref().expect("rgb palette");
        assert_eq!(
            palette[128],
            transform.apply_with_options([128, 128, 128, 128], 0, false)
        );
    }

    /// A /Separation image whose /Alternate is an ICCBased CMYK profile now
    /// feeds the ink passes: its tint ramp becomes the indexed CMYK palette
    /// (the tint transform's device components) tagged with that profile, so
    /// an isolated /DeviceCMYK page group records the image in both passes.
    /// The baked RGB ramp stays as the no-ink fallback.
    #[test]
    fn a_separation_cmyk_alternate_image_joins_the_ink_passes() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let tint = Object::Dictionary(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![0.into(), 0.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 1.into(), 0.into(), 0.into()],
            "N" => Object::Integer(1),
        });
        let space = Object::Array(vec![
            Object::Name(b"Separation".to_vec().into()),
            Object::Name(b"Spot".to_vec().into()),
            Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(profile_id),
            ]),
            tint,
        ]);
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => space,
            },
            vec![128],
        ));
        let (mut doc, page_id) = page_with_resources(
            doc,
            dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        );
        if let Some(Object::Dictionary(page)) = doc.objects.get_mut(&page_id) {
            page.set(
                "Group",
                dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceCMYK" },
            );
        }

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = list.ops.as_slice() else {
            panic!("expected a CMYK group, got {:?}", list.ops);
        };
        let image_in = |ops: &[DrawOp]| -> ImageData {
            ops.iter()
                .find_map(|op| match op {
                    DrawOp::Image { image, .. } => Some((**image).clone()),
                    _ => None,
                })
                .expect("the image is recorded in the pass")
        };
        let cmy_image = image_in(cmy);
        let k_image = image_in(k);
        assert_eq!(cmy_image.color_space, ImageColorSpace::Indexed);
        let cmyk = cmy_image.cmyk_palette.as_deref().expect("cmyk palette");
        assert_eq!(cmyk.len(), 256);
        // The tint transform ramps only M from 0 to 1.
        assert_eq!(cmyk[128], [0, 128, 0, 0]);
        assert!(matches!(
            cmy_image.cmyk_palette_icc.as_deref(),
            Some(IccProfile::Cmyk(_))
        ));
        assert!(
            cmy_image.palette.is_some(),
            "the baked RGB fallback remains"
        );
        assert!(k_image.cmyk_palette.is_some());

        // The passes recover the palette tint, and a /DeviceCMYK group has no
        // ICC link, so the combine uses the same table conversion as a fill.
        let tint = cmyk[128];
        let want = torcular_display::cmyk::to_rgb(tint[0], tint[1], tint[2], tint[3]);
        let pixel = rendered_pixel_at(&list, 200.0, 200.0, 50, 150);
        assert_eq!(&pixel[..3], &want[..], "{pixel:?}");
    }

    /// The inline reader fills the same ink fields for a named /Separation
    /// whose /Alternate is an ICCBased CMYK profile.
    #[test]
    fn an_inline_separation_cmyk_alternate_builds_the_ink_palette() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let tint = Object::Dictionary(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![0.into(), 0.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 1.into(), 0.into(), 0.into()],
            "N" => Object::Integer(1),
        });
        let space = Object::Array(vec![
            Object::Name(b"Separation".to_vec().into()),
            Object::Name(b"Spot".to_vec().into()),
            Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(profile_id),
            ]),
            tint,
        ]);
        let (mut doc, page_id) = page_with_resources(
            doc,
            dictionary! {
                "ColorSpace" => dictionary! { "CS2" => space },
            },
            b"q 100 0 0 100 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS2 ID \x80 EI Q".to_vec(),
        );
        if let Some(Object::Dictionary(page)) = doc.objects.get_mut(&page_id) {
            page.set(
                "Group",
                dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceCMYK" },
            );
        }

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = list.ops.as_slice() else {
            panic!("expected a CMYK group, got {:?}", list.ops);
        };
        for ops in [cmy.as_slice(), k.as_slice()] {
            let image = find_image(ops).expect("the inline image is recorded in the pass");
            assert_eq!(image.color_space, ImageColorSpace::Indexed);
            let cmyk = image.cmyk_palette.as_deref().expect("cmyk palette");
            assert_eq!(cmyk.len(), 256);
            assert_eq!(cmyk[128], [0, 128, 0, 0]);
            assert!(matches!(
                image.cmyk_palette_icc.as_deref(),
                Some(IccProfile::Cmyk(_))
            ));
            assert!(image.palette.is_some(), "the baked RGB fallback remains");
        }
    }

    #[test]
    fn a_form_without_color_spaces_inherits_the_page_default_cmyk() {
        // A form's own /Resources replaces the page dictionary for names it
        // lists, but a resource type it omits is looked up further out
        // (pdfium CPDF_Form::ChooseResourcesOfType), so the page's
        // /DefaultCMYK still converts the form's DeviceCMYK image and fill.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceCMYK",
            },
            vec![0, 255, 0, 0],
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "FormType" => 1,
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "XObject" => dictionary! {
                        "Im0" => Object::Reference(image_id),
                    },
                },
            },
            b"/Im0 Do 0 1 0 0 k 0 0 10 10 re f".to_vec(),
        ));
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Fm0 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => dictionary! {
                "ColorSpace" => dictionary! {
                    "DefaultCMYK" => vec![
                        Object::Name(b"ICCBased".to_vec().into()),
                        Object::Reference(profile_id),
                    ],
                },
                "XObject" => dictionary! {
                    "Fm0" => Object::Reference(form_id),
                },
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_, list) = interpreter.finish_page();

        fn visit(ops: &[DrawOp], f: &mut impl FnMut(&DrawOp)) {
            for op in ops {
                f(op);
                match op {
                    DrawOp::Clip { ops, .. }
                    | DrawOp::Group { ops, .. }
                    | DrawOp::SoftMask { ops, .. }
                    | DrawOp::StencilMask { ops, .. } => visit(ops, f),
                    DrawOp::CmykGroup { cmy, k, .. } => {
                        visit(cmy, f);
                        visit(k, f);
                    }
                    _ => {}
                }
            }
        }
        let mut image_seen = false;
        let mut fill = None;
        visit(&list.ops, &mut |op| match op {
            DrawOp::Image { image, .. } => {
                assert!(
                    matches!(
                        image.icc.as_deref(),
                        Some(IccProfile::Cmyk(_))
                    ),
                    "the form image inherited the page DefaultCMYK"
                );
                image_seen = true;
            }
            DrawOp::Path {
                fill: Some(color), ..
            } => fill = Some(*color),
            _ => {}
        });
        assert!(image_seen, "the form painted its image");
        let expected = transform.apply([0, 255, 0, 0]);
        let fill = fill.expect("the form painted a fill");
        assert_eq!(
            &fill[..3],
            &[
                f32::from(expected[0]) / 255.0,
                f32::from(expected[1]) / 255.0,
                f32::from(expected[2]) / 255.0,
            ]
        );
    }

    #[test]
    fn a_chained_icc_alternate_is_refused() {
        // /Alternate must not itself be ICCBased.  Refusing it keeps a
        // malformed chain finite; the outer space then falls back by /N.
        let mut doc = Document::new();
        let profile = bad_profile(&mut doc);
        let inner = Object::Array(vec![
            Object::Name(b"ICCBased".to_vec().into()),
            profile.clone(),
        ]);
        let space = parse_color_space(
            &doc,
            &Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                profile,
                inner,
            ]),
        );
        assert!(matches!(space, Some(PdfColorSpace::Cmyk { icc: None })));
    }
