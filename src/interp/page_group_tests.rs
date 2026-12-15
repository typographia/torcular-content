    use super::*;
    use torcular_syntax::lopdf::Stream;

    fn page_with_own_group(
        group: Option<torcular_syntax::Dictionary>,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let mut page = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        };
        if let Some(group) = group {
            page.set("Group", group);
        }
        let page_id = doc.add_object(page);
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn page_display_list(group: Option<torcular_syntax::Dictionary>, content: &str) -> DisplayList {
        let (doc, page_id) = page_with_own_group(group, content);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter.finish_page().1
    }

    fn painted_pixel_at(list: &DisplayList, x: usize, y: usize) -> [u8; 4] {
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(list, &viewport).expect("renders");
        let offset = (y * pixmap.width() as usize + x) * 4;
        pixmap.data()[offset..offset + 4]
            .try_into()
            .expect("four channels")
    }

    /// The pixel at device (50, 150): inside the painted 0..100 square of the
    /// 200x200 page.
    fn painted_pixel(list: &DisplayList) -> [u8; 4] {
        painted_pixel_at(list, 50, 150)
    }

    /// Whether any op is a group nested inside a clip (an appearance's own
    /// transparency group).
    fn find_nested_group(ops: &[DrawOp]) -> bool {
        ops.iter().any(|op| match op {
            DrawOp::Group { .. } | DrawOp::CmykGroup { .. } => true,
            DrawOp::Clip { ops, .. } => find_nested_group(ops),
            _ => false,
        })
    }


    fn page_with_annotation(
        page_group: Option<torcular_syntax::Dictionary>,
        content: &str,
        appearance_group: Option<torcular_syntax::Dictionary>,
        appearance: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let mut form_dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "FormType" => 1,
            "BBox" => vec![0.into(), 0.into(), 160.into(), 160.into()],
            "Resources" => dictionary! {
                "ExtGState" => dictionary! {
                    "M" => dictionary! { "BM" => "Multiply" },
                },
            },
        };
        if let Some(group) = appearance_group {
            form_dict.set("Group", group);
        }
        let form_id = doc.add_object(Stream::new(form_dict, appearance.as_bytes().to_vec()));
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![20.into(), 20.into(), 180.into(), 180.into()],
            "AP" => dictionary! { "N" => form_id },
            "F" => 4,
        });
        let mut page = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Annots" => vec![Object::Reference(annot_id)],
        };
        if let Some(group) = page_group {
            page.set("Group", group);
        }
        let page_id = doc.add_object(page);
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn annotated_display_list(
        page_group: Option<torcular_syntax::Dictionary>,
        content: &str,
        appearance_group: Option<torcular_syntax::Dictionary>,
        appearance: &str,
    ) -> DisplayList {
        let (doc, page_id) = page_with_annotation(page_group, content, appearance_group, appearance);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        interpreter.finish_page().1
    }

    #[test]
    fn an_appearance_group_is_honoured() {
        // A form XObject's /Group is a transparency group wherever it is
        // painted, annotation appearance streams included.
        let list = annotated_display_list(
            None,
            "1 1 1 rg 0 0 200 200 re f",
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 160 160 re f",
        );
        assert!(
            find_nested_group(&list.ops),
            "expected the appearance's grey group"
        );
    }

    #[test]
    fn an_appearance_composites_over_the_greyed_page() {
        // The appearance is painted after the page group, so its blend sees
        // the page as the group left it: a /Multiply red over the greyed blue
        // page multiplies with 18, not with the page's blue.
        let list = annotated_display_list(
            Some(dictionary! { "S" => "Transparency", "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 200 200 re f",
            None,
            "/M gs 1 0 0 rg 0 0 160 160 re f",
        );
        let inside = painted_pixel_at(&list, 100, 100);
        assert_eq!(inside, [18, 0, 0, 255], "{inside:?}");
    }

    #[test]
    fn the_page_group_does_not_include_annotation_appearances() {
        // pdf.js draws annotations on their own canvas and MuPDF paints them
        // after the page group, so an appearance keeps the device space: the
        // page content is greyed and the blue appearance stays blue.
        let list = annotated_display_list(
            Some(dictionary! { "S" => "Transparency", "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 200 200 re f",
            None,
            "0 0 1 rg 0 0 160 160 re f",
        );
        assert!(
            matches!(
                list.ops.first(),
                Some(DrawOp::Group { gray: true, .. })
            ),
            "{:?}",
            list.ops.first()
        );
        assert_eq!(list.ops.len(), 2, "the appearance stays outside the group");
        let inside = painted_pixel_at(&list, 100, 100);
        assert!(inside[2] > 240 && inside[0] < 16, "appearance: {inside:?}");
        let outside = painted_pixel_at(&list, 5, 5);
        assert!(
            outside[..3].iter().all(|channel| (17..=19).contains(channel)),
            "page content: {outside:?}"
        );
    }

    #[test]
    fn a_gray_page_group_wraps_the_page() {
        // ISO 32000-1 11.4.7: the page is a transparency group of its own, so
        // an isolated page group whose /CS is DeviceGray blends the page in
        // grey.
        let list = page_display_list(
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 100 100 re f",
        );
        assert!(matches!(
            list.ops.as_slice(),
            [DrawOp::Group { gray: true, .. }]
        ));
        let pixel = painted_pixel(&list);
        assert!(
            pixel[..3].iter().all(|channel| (17..=19).contains(channel)),
            "{pixel:?}"
        );
    }

    #[test]
    fn a_page_group_space_applies_without_the_i_entry() {
        // The page group is isolated whatever /I says - the paper is its
        // backdrop - and MuPDF greys a page under /CS /DeviceGray with no
        // /I at all.  A form group would need /I true for this.
        let list = page_display_list(
            Some(dictionary! { "S" => "Transparency", "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 100 100 re f",
        );
        assert!(matches!(
            list.ops.as_slice(),
            [DrawOp::Group { gray: true, .. }]
        ));
        let pixel = painted_pixel(&list);
        assert!(
            pixel[..3].iter().all(|channel| (17..=19).contains(channel)),
            "{pixel:?}"
        );
    }

    /// A 200x200 page whose own group /CS and whose image /ColorSpace are
    /// both /ICCBased CMYK profiles (possibly different streams).
    fn page_with_icc_image(group: Vec<u8>, image: Vec<u8>) -> (Document, ObjectId) {
        page_with_icc_image_parts(
            group,
            image,
            [0, 0, 0, 255],
            b"q 200 0 0 200 0 0 cm /Im1 Do Q",
        )
    }

    /// The same page with a chosen source sample and content stream, so a
    /// test can put marks under different `ri` settings.
    fn page_with_icc_image_parts(
        group: Vec<u8>,
        image: Vec<u8>,
        pixel: [u8; 4],
        content: &[u8],
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let group_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, group));
        let image_profile = doc.add_object(Stream::new(dictionary! { "N" => 4 }, image));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(image_profile),
                ],
            },
            pixel.to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(group_id),
                ],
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
        (doc, page_id)
    }

    fn run_icc_image_page(group: Vec<u8>, image: Vec<u8>) -> DisplayList {
        let (doc, page_id) = page_with_icc_image(group, image);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter.finish_page().1
    }

    fn run_icc_image_page_parts(
        group: Vec<u8>,
        image: Vec<u8>,
        pixel: [u8; 4],
        content: &[u8],
    ) -> DisplayList {
        let (doc, page_id) = page_with_icc_image_parts(group, image, pixel, content);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter.finish_page().1
    }

    /// The image `ri` selects the A2B table used to link its samples into
    /// the group, so the two halves of the page land on different pass tints
    /// and different rendered pixels.
    #[test]
    fn an_image_in_a_cmyk_group_uses_the_rendering_intent() {
        let Ok(group) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let image = crate::interp::tests::differing_relative(group.clone());
        let group_transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&group).expect("group");
        let image_transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&image).expect("image");
        let content: &[u8] = b"q 100 0 0 100 0 0 cm /Im1 Do Q /RelativeColorimetric ri q 100 0 0 100 100 0 cm /Im1 Do Q";
        let list = run_icc_image_page_parts(group, image, [0, 255, 0, 0], content);
        let [DrawOp::CmykGroup { cmy, intent, .. }] = list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", list.ops);
        };
        assert_eq!(*intent, 0, "a page group has no single Do");
        let intents: Vec<u8> = cmy
            .iter()
            .filter_map(|op| match op {
                DrawOp::Image { intent, .. } => Some(*intent),
                _ => None,
            })
            .collect();
        assert_eq!(intents, vec![0, 1], "{cmy:?}");
        let mapped = |intent: u8| {
            torcular_display::cmyk_icc::CmykIccTransform::link(
                &image_transform,
                &group_transform,
                [0, 255, 0, 0],
                intent,
            )
            .expect("link")
        };
        let perceptual = mapped(0);
        let relative = mapped(1);
        assert_ne!(perceptual, relative, "the tampered A2B1 must differ");
        let want = |mapped: [u8; 4]| group_transform.apply_with_intent(mapped, 0);
        let left = painted_pixel_at(&list, 50, 150);
        assert_eq!(&left[..3], &want(perceptual)[..], "{left:?}");
        let right = painted_pixel_at(&list, 150, 150);
        assert_eq!(&right[..3], &want(relative)[..], "{right:?}");
    }

    #[test]
    fn a_cmyk_group_accepts_an_image_with_the_same_icc_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        // The two streams parse into distinct Arcs, so the gate compares the
        // parsed profiles, not their addresses.
        let list = run_icc_image_page(profile.clone(), profile);
        assert!(
            matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
    }

    /// A page whose /Transparency group is /ICCBased CMYK with a 16-bit CMYK
    /// JPX image.  /BitsPerComponent is optional for JPX (ISO 32000-1
    /// Table 89), so the codestream depth must not keep the image out of the
    /// ink passes.
    fn run_cmyk_jpx_group(group: Vec<u8>, image: Vec<u8>, dict_bits: Option<i64>) -> DisplayList {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let group_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, group));
        let image_stream = match dict_bits {
            Some(bits) => Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 32,
                    "Height" => 32,
                    "BitsPerComponent" => bits,
                    "ColorSpace" => "DeviceCMYK",
                    "Filter" => "JPXDecode",
                },
                image,
            ),
            None => Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 32,
                    "Height" => 32,
                    "ColorSpace" => "DeviceCMYK",
                    "Filter" => "JPXDecode",
                },
                image,
            ),
        };
        let image_id = doc.add_object(image_stream);
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/Im1 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(group_id),
                ],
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
        interpreter.finish_page().1
    }

    #[test]
    fn a_sixteen_bit_cmyk_jpx_joins_the_ink_passes() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-render/tests/fixtures/jpx-cmyk16.jp2"
        );
        let Ok(image) = std::fs::read(path) else {
            return;
        };
        for dict_bits in [None, Some(16)] {
            let list = run_cmyk_jpx_group(profile.clone(), image.clone(), dict_bits);
            let [DrawOp::CmykGroup { cmy, k, .. }] = list.ops.as_slice() else {
                panic!(
                    "expected a CMYK group for {dict_bits:?}, got {:?}",
                    list.ops
                );
            };
            assert!(
                cmy.iter().any(|op| matches!(op, DrawOp::Image { .. })),
                "cmy pass lacks the image: {cmy:?}"
            );
            assert!(
                k.iter().any(|op| matches!(op, DrawOp::Image { .. })),
                "k pass lacks the image: {k:?}"
            );
        }
    }

    /// Flips one byte at the end of the A2B0 tag's data, leaving the profile
    /// parseable but different from the original.
    fn tampered_cmyk(mut profile: Vec<u8>) -> Vec<u8> {
        let count = u32::from_be_bytes(profile[128..132].try_into().unwrap()) as usize;
        for index in 0..count {
            let entry = 132 + index * 12;
            if &profile[entry..entry + 4] == b"A2B0" {
                let offset =
                    u32::from_be_bytes(profile[entry + 4..entry + 8].try_into().unwrap()) as usize;
                let size =
                    u32::from_be_bytes(profile[entry + 8..entry + 12].try_into().unwrap()) as usize;
                profile[offset + size - 1] ^= 0x01;
                return profile;
            }
        }
        profile
    }

    fn run_icc_shading_page(group: Vec<u8>, shading: Vec<u8>) -> DisplayList {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let group_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, group));
        let shading_profile = doc.add_object(Stream::new(dictionary! { "N" => 4 }, shading));
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(shading_profile),
            ],
            "Coords" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Function" => dictionary! {
                "FunctionType" => 2,
                "Domain" => vec![0.into(), 1.into()],
                "C0" => vec![0.into(), 1.into(), 0.into(), 0.into()],
                "C1" => vec![0.into(), 1.into(), 0.into(), 0.into()],
                "N" => 1,
            },
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/Sh1 sh".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(group_id),
                ],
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
        interpreter.finish_page().1
    }

    #[test]
    fn a_cmyk_group_takes_an_icc_shading_with_its_own_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let list = run_icc_shading_page(profile.clone(), profile);
        assert!(
            matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
    }

    /// Flattens a shading's first stop to its four pass channels.
    fn shading_stop(ops: &[DrawOp]) -> Option<[f32; 4]> {
        ops.iter().find_map(|op| match op {
            DrawOp::Shading { shading, .. } => shading.stops.first().map(|stop| stop.1),
            DrawOp::Clip { ops, .. } => shading_stop(ops),
            _ => None,
        })
    }

    /// A shading whose ICC profile is not the group's is linked through the
    /// PCS (the group has a B2A table), so the passes paint the complement of
    /// the group-space tint rather than declining the whole group.
    #[test]
    fn a_cmyk_group_links_an_icc_shading_with_another_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let shading = tampered_cmyk(profile.clone());
        let source = torcular_display::cmyk_icc::CmykIccTransform::parse(&shading).expect("source");
        let group = torcular_display::cmyk_icc::CmykIccTransform::parse(&profile).expect("group");
        let list = run_icc_shading_page(profile, shading);
        let [DrawOp::CmykGroup { cmy, k, intent, .. }] = list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", list.ops);
        };
        assert_eq!(*intent, 0);
        let mapped =
            torcular_display::cmyk_icc::CmykIccTransform::link(&source, &group, [0, 255, 0, 0], 0)
                .expect("link");
        let want = |channel: usize| f32::from(mapped[channel]) / 255.0;
        let cmy_stop = shading_stop(cmy).expect("a CMY shading");
        let k_stop = shading_stop(k).expect("a K shading");
        for channel in 0..3 {
            assert!(
                (cmy_stop[channel] - (1.0 - want(channel))).abs() < 1e-5,
                "CMY stop {cmy_stop:?}, mapped {mapped:?}"
            );
        }
        for channel in 0..3 {
            assert!(
                (k_stop[channel] - (1.0 - want(3))).abs() < 1e-5,
                "K stop {k_stop:?}, mapped {mapped:?}"
            );
        }
    }

    /// Without a B2A table the group cannot be a link destination and the
    /// group falls back to its ordinary RGB rendering.
    #[test]
    fn a_cmyk_group_declines_a_shading_when_it_has_no_reverse() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let list = run_icc_shading_page(without_reverse(profile.clone()), profile);
        assert!(
            !matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
    }

    #[test]
    fn a_cmyk_group_converts_a_mark_with_another_icc_profile() {
        // A mark in one ICC CMYK space painted into a group whose /CS is a
        // different ICC CMYK space is converted through the PCS first
        // (ISO 32000-1 11.6.6 Table 147).
        let Ok(group) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let fill_profile = tampered_cmyk(group.clone());
        let group_transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&group).expect("group");
        let fill_transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&fill_profile).expect("fill");

        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let group_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, group));
        let fill_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, fill_profile));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(fill_id),
                ],
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/CS1 cs 0 1 0 0 scn 0 0 100 100 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(group_id),
                ],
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
        let (_layout, list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", list.ops);
        };
        let fill = |ops: &[DrawOp]| -> [f32; 4] {
            ops.iter()
                .find_map(|op| match op {
                    DrawOp::Path {
                        fill: Some(fill), ..
                    } => Some(*fill),
                    _ => None,
                })
                .expect("a filled path")
        };
        let mapped = torcular_display::cmyk_icc::CmykIccTransform::link(
            &fill_transform,
            &group_transform,
            [0, 255, 0, 0],
            0,
        )
        .expect("link");
        let want = |channel: usize| f32::from(mapped[channel]) / 255.0;
        let cmy_fill = fill(cmy);
        for channel in 0..3 {
            assert!(
                (cmy_fill[channel] - (1.0 - want(channel))).abs() < 0.002,
                "CMY pass {cmy_fill:?}, mapped {mapped:?}"
            );
        }
        let k_fill = fill(k);
        for channel in 0..3 {
            assert!(
                (k_fill[channel] - (1.0 - want(3))).abs() < 0.002,
                "K pass {k_fill:?}, mapped {mapped:?}"
            );
        }
    }

    /// A form CMYK group keeps the `ri` in force at its Do and combines its
    /// two passes with that table (a page group has no single Do and uses
    /// the default).
    #[test]
    fn a_form_cmyk_group_combines_its_passes_with_the_intent_at_do() {
        let Ok(base) = std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let profile = crate::interp::tests::differing_relative(base);
        let transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let perceptual = transform.apply_with_intent([0, 255, 0, 0], 0);
        let relative = transform.apply_with_intent([0, 255, 0, 0], 1);
        assert_ne!(perceptual, relative, "the tampered A2B1 must differ");

        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Group" => dictionary! {
                    "S" => "Transparency",
                    "I" => true,
                    "CS" => vec![
                        Object::Name(b"ICCBased".to_vec().into()),
                        Object::Reference(profile_id),
                    ],
                },
            },
            b"0 1 0 0 k 0 0 100 100 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/RelativeColorimetric ri q /Fm1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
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
        let (_layout, list) = interpreter.finish_page();
        let Some(DrawOp::CmykGroup { intent, .. }) = crate::interp::tests::find_group(&list.ops)
        else {
            panic!("expected two ink passes, got {:?}", list.ops);
        };
        assert_eq!(*intent, 1, "the Do-time intent");
        let pixel = painted_pixel_at(&list, 50, 150);
        assert_eq!(&pixel[..3], &relative[..], "{pixel:?}");
    }
    /// Renames every B2A tag, leaving a profile with only a forward A2B
    /// direction: it still parses but cannot be a group destination.
    fn without_reverse(mut profile: Vec<u8>) -> Vec<u8> {
        let count = u32::from_be_bytes(profile[128..132].try_into().unwrap()) as usize;
        for index in 0..count {
            let entry = 132 + index * 12;
            if &profile[entry..entry + 3] == b"B2A" {
                profile[entry..entry + 4].copy_from_slice(b"zzzz");
            }
        }
        profile
    }

    #[test]
    fn a_cmyk_group_links_an_image_with_another_profile() {
        // The image profile is converted into the group's through the PCS
        // (ISO 32000-1 11.6.6), so the pass result matches the image's own
        // device->sRGB conversion and not a raw sample reinterpretation.
        let Ok(group) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let image = tampered_cmyk(group.clone());
        let expected =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&image).expect("image profile");
        let list = run_icc_image_page(group, image);
        assert!(
            matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
        let pixel = painted_pixel(&list);
        let want = expected.apply([0, 0, 0, 255]);
        for channel in 0..3 {
            let delta = i32::from(pixel[channel]) - i32::from(want[channel]);
            assert!(delta.abs() <= 2, "{pixel:?} vs {want:?}");
        }
    }

    #[test]
    fn a_cmyk_group_falls_back_when_its_profile_has_no_reverse() {
        let Ok(group) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let list = run_icc_image_page(without_reverse(group.clone()), tampered_cmyk(group));
        assert!(
            !matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
    }

    #[test]
    fn a_cmyk_page_group_records_two_ink_passes() {
        let list = page_display_list(
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceCMYK" }),
            "0 1 0 0 k 0 0 100 100 re f 0 0 0 1 k 0 0 50 50 re f",
        );
        match list.ops.as_slice() {
            [DrawOp::CmykGroup { cmy, k, .. }] => {
                assert_eq!(cmy.len(), 2);
                assert_eq!(k.len(), 2);
            }
            other => panic!("expected two ink passes, got {other:?}"),
        }
    }

    #[test]
    fn a_cmyk_page_group_icc_reaches_the_display_list() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! {
                "N" => 4,
                "Alternate" => "DeviceCMYK",
            },
            profile,
        ));
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 1 0 0 k 0 0 100 100 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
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
        let (_layout, list) = interpreter.finish_page();
        match list.ops.as_slice() {
            [DrawOp::CmykGroup { icc: Some(icc), .. }] => {
                assert!(
                    matches!(icc.as_ref(), IccProfile::Cmyk(_)),
                    "expected a CMYK profile, got {icc:?}"
                );
            }
            other => panic!("expected an ICC CMYK group, got {other:?}"),
        }
    }

    /// A tiling cell is content, not an opaque image: its CMYK marks were
    /// recorded under each ink pass, so the group can blend it in CMYK.  The
    /// magenta cell must be complemented per pass (CMY -> [1,0,1], K -> white)
    /// for the two buffers to combine into the original tint.
    #[test]
    fn a_cmyk_page_group_tints_a_tiling_pattern_cell() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "Resources" => Dictionary::default(),
            },
            b"0 1 0 0 k 0 0 10 10 re f".to_vec(),
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs /Pattern cs /P1 scn 0 0 100 100 re f"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();

        fn path_fill(ops: &[DrawOp]) -> Option<[f32; 4]> {
            for op in ops {
                match op {
                    DrawOp::Path { fill: Some(fill), .. } => return Some(*fill),
                    DrawOp::Clip { ops, .. } => {
                        if let Some(fill) = path_fill(ops) {
                            return Some(fill);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        fn cell_fill(ops: &[DrawOp]) -> Option<[f32; 4]> {
            for op in ops {
                match op {
                    DrawOp::TilingPattern { pattern, .. } => return path_fill(&pattern.cell.ops),
                    DrawOp::Clip { ops, .. } => {
                        if let Some(fill) = cell_fill(ops) {
                            return Some(fill);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        match display_list.ops.as_slice() {
            [DrawOp::CmykGroup { cmy, k, .. }] => {
                assert_eq!(cell_fill(cmy), Some([1.0, 0.0, 1.0, 1.0]), "cmy={cmy:?}");
                assert_eq!(cell_fill(k), Some([1.0, 1.0, 1.0, 1.0]), "k={k:?}");
            }
            other => panic!("expected two ink passes, got {other:?}"),
        }
        // Magenta multiplied onto yellow is red in CMYK (0,1,1,0), which the
        // pdfium table renders as (238,29,35).  The RGB fallback blends the
        // already-converted magenta (237,2,140) with yellow and lands on
        // (237,2,0), so the pixel tells the two paths apart.
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    /// A DeviceCMYK image's samples are CMYK tints, so the group can record
    /// them per pass exactly like a `k` colour.  Magenta multiplied onto
    /// yellow is (0,1,1,0) -> (238,29,35) through pdfium's table; the RGB
    /// fallback would convert the magenta image first and land on (237,2,0).
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_image() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerComponent" => 8,
            },
            vec![0, 255, 0, 0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = display_list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", display_list.ops);
        };
        let ink_of = |ops: &[DrawOp]| -> Option<InkPass> {
            ops.iter().find_map(|op| match op {
                DrawOp::Image { ink, .. } => *ink,
                DrawOp::Clip { ops, .. } => ops.iter().find_map(|op| match op {
                    DrawOp::Image { ink, .. } => *ink,
                    _ => None,
                }),
                _ => None,
            })
        };
        assert_eq!(ink_of(cmy), Some(InkPass::Cmy));
        assert_eq!(ink_of(k), Some(InkPass::K));
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    #[test]
    fn a_cmyk_page_group_tints_an_indexed_cmyk_image() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let lookup_id = doc.add_object(Stream::new(
            dictionary! {},
            vec![0, 255, 0, 0, 0, 0, 0, 0],
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => vec![
                    Object::Name("Indexed".into()),
                    Object::Name("DeviceCMYK".into()),
                    Object::Integer(1),
                    Object::Reference(lookup_id),
                ],
                "BitsPerComponent" => 8,
            },
            vec![0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = display_list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", display_list.ops);
        };
        let ink_of = |ops: &[DrawOp]| -> Option<InkPass> {
            ops.iter().find_map(|op| match op {
                DrawOp::Image { ink, .. } => *ink,
                DrawOp::Clip { ops, .. } => ops.iter().find_map(|op| match op {
                    DrawOp::Image { ink, .. } => *ink,
                    _ => None,
                }),
                _ => None,
            })
        };
        assert_eq!(ink_of(cmy), Some(InkPass::Cmy));
        assert_eq!(ink_of(k), Some(InkPass::K));
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    /// A DeviceCMYK axial shading keeps its source components, so each ink
    /// pass can rebuild the stops as complements.  Magenta multiplied over
    /// yellow is the same (0,1,1,0) -> (238,29,35) as the image and cell
    /// tests; the RGB fallback would land on (237,2,0).
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_shading() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceCMYK",
            "Coords" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Function" => dictionary! {
                "FunctionType" => 2,
                "Domain" => vec![0.into(), 1.into()],
                "C0" => vec![0.into(), 1.into(), 0.into(), 0.into()],
                "C1" => vec![0.into(), 1.into(), 0.into(), 0.into()],
                "N" => 1,
            },
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs /Sh1 sh".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = display_list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", display_list.ops);
        };
        let stops_of = |ops: &[DrawOp]| -> Option<[f32; 4]> {
            ops.iter().find_map(|op| match op {
                DrawOp::Shading { shading, .. } => shading.stops.first().map(|stop| stop.1),
                DrawOp::Clip { ops, .. } => ops.iter().find_map(|op| match op {
                    DrawOp::Shading { shading, .. } => shading.stops.first().map(|stop| stop.1),
                    _ => None,
                }),
                _ => None,
            })
        };
        assert_eq!(stops_of(cmy), Some([1.0, 0.0, 1.0, 1.0]));
        assert_eq!(stops_of(k), Some([1.0, 1.0, 1.0, 1.0]));
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    /// A /SMask is an alpha plane; it does not change the colour samples, so a
    /// CMYK image with a soft mask still joins the passes.  Magenta multiplied
    /// onto yellow at the mask's 128/255 is (0,0.5,1,0), which the pdfium
    /// table renders as (247,147,29); without the mask the same mark is
    /// (238,29,35), and the RGB fallback halves already-converted colours.
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_image_with_an_smask() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let smask_id = doc.add_object(Stream::new(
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
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerComponent" => 8,
                "SMask" => Object::Reference(smask_id),
            },
            vec![0, 255, 0, 0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [247, 147, 29, 255]);
    }

    #[test]
    fn a_cmyk_page_group_unmattes_a_cmyk_image() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let smask_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
                "Matte" => vec![0.into(), 0.into(), 0.into(), 0.into()],
            },
            vec![128],
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerComponent" => 8,
                "SMask" => Object::Reference(smask_id),
            },
            vec![0, 128, 0, 0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [247, 147, 29, 255]);
    }

    /// A /Mask stencil is an alpha plane like /SMask; a CMYK image with one
    /// still joins the passes.  The stencil's 0 sample paints, 1 is
    /// transparent, stretched over the image box.
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_image_with_a_mask() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let mask_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "ImageMask" => true,
                "BitsPerComponent" => 1,
            },
            vec![0b0100_0000],
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerComponent" => 8,
                "Mask" => Object::Reference(mask_id),
            },
            vec![0, 255, 0, 0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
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
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 25, 155), [238, 29, 35, 255]);
        assert_eq!(painted_pixel_at(&display_list, 75, 155), [255, 241, 1, 255]);
    }

    /// The type 1 path stores CMYK bytes per sample; each pass must complement
    /// them before the texture reaches the rasteriser.
    #[test]
    fn sampled_shading_pixels_are_complemented_per_pass() {
        let shading = ShadingData {
            kind: ShadingKind::Sampled {
                bounds: Rect::new(0, 0, 1_000_000, 1_000_000),
                clip: None,
                background: None,
                width: 1,
                height: 1,
                bottom_up: true,
                pixels: Arc::new(vec![237, 2, 140, 255]),
            },
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            stops: Vec::new(),
            extend: [false, false],
            background: None,
            bbox: None,
            cmyk_stops: None,
            cmyk_background: None,
            cmyk_pixels: Some(Arc::new(vec![0, 255, 0, 0])),
            source: None,
            icc: None,
        };
        let pixels = |pass| match shading_for_ink(&shading, Some(pass), None, 0, Bpc::Off)
            .expect("no link needed")
            .kind
        {
            ShadingKind::Sampled { pixels, .. } => pixels.as_ref().clone(),
            _ => panic!("expected a sampled shading"),
        };
        assert_eq!(pixels(InkPass::Cmy), vec![255, 0, 255, 255]);
        assert_eq!(pixels(InkPass::K), vec![255, 255, 255, 255]);
    }

    fn differing_cmyk_profile() -> Option<Arc<IccProfile>> {
        let base =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc").ok()?;
        Some(Arc::new(IccProfile::parse(
            &crate::interp::tests::differing_relative(base),
        )?))
    }

    fn pixel_channels(color: [f32; 4]) -> [u8; 4] {
        [
            (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            255,
        ]
    }

    /// A type 1 shading keeps the source components behind its texture, so a
    /// page intent other than the parse-time intent 0 re-converts the pixels.
    /// The Arc in the resource cache is never mutated.
    #[test]
    fn a_sampled_shading_reconverts_its_pixels_for_the_intent() {
        let Some(profile) = differing_cmyk_profile() else {
            return;
        };
        let sources = Arc::new(vec![0u8, 255, 0, 0, 40, 60, 80, 100]);
        let baked = |intent: u8| -> Vec<u8> {
            let mut out = Vec::new();
            for pixel in sources.chunks_exact(4) {
                let color = profile
                    .convert_components(
                        &[
                            f32::from(pixel[0]) / 255.0,
                            f32::from(pixel[1]) / 255.0,
                            f32::from(pixel[2]) / 255.0,
                            f32::from(pixel[3]) / 255.0,
                        ],
                        intent,
                        Bpc::Off,
                    )
                    .expect("convert");
                out.extend_from_slice(&pixel_channels(color));
            }
            out
        };
        let shading = ShadingData {
            kind: ShadingKind::Sampled {
                bounds: Rect::new(0, 0, 1_000_000, 1_000_000),
                clip: None,
                background: None,
                width: 2,
                height: 1,
                bottom_up: true,
                pixels: Arc::new(baked(0)),
            },
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            stops: Vec::new(),
            extend: [false, false],
            background: None,
            bbox: None,
            cmyk_stops: None,
            cmyk_background: None,
            cmyk_pixels: Some(sources.clone()),
            source: Some(ShadingSource {
                profile: Arc::clone(&profile),
                stops: Arc::new(Vec::new()),
                background: None,
                pixels: Some(Arc::clone(&sources)),
            }),
            icc: Some(Arc::clone(&profile)),
        };
        let sampled = |shading: &ShadingData| match &shading.kind {
            ShadingKind::Sampled { pixels, .. } => pixels.as_ref().clone(),
            _ => panic!("expected a sampled shading"),
        };
        let default = shading_with_policy(&shading, 0, Bpc::Off).expect("identity");
        assert_eq!(sampled(&default), baked(0), "intent 0 must stay baked");
        let relative = shading_with_policy(&shading, 1, Bpc::Off).expect("relative");
        assert_ne!(sampled(&relative), baked(0), "the relative table differs");
        assert_eq!(
            sampled(&relative),
            baked(1),
            "re-conversion matches the profile"
        );
        // Without source pixels (the over-limit fallback) the parse-time
        // texture is kept as is.
        let mut fallback = shading.clone();
        fallback.source.as_mut().expect("source").pixels = None;
        assert_eq!(
            sampled(&shading_with_policy(&fallback, 1, Bpc::Off).expect("fallback")),
            baked(0)
        );
    }

    /// The parser fills the source texture for a type 1 shading whose space
    /// is an ICC CMYK profile, in the same row order as the RGBA pixels.
    #[test]
    fn a_type1_icc_shading_keeps_its_source_pixels() {
        let Some(profile) = differing_cmyk_profile() else {
            return;
        };
        let mut doc = Document::new();
        let profile_bytes =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
                .map(crate::interp::tests::differing_relative)
                .expect("profile");
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile_bytes));
        let shading = dictionary! {
            "ShadingType" => 1,
            "ColorSpace" => vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(profile_id),
            ],
            "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Function" => dictionary! {
                "FunctionType" => 2,
                "C0" => vec![0.into(), 1.into(), 0.into(), 0.into()],
                "C1" => vec![1.into(), 0.into(), 0.into(), 0.into()],
                "N" => 1,
            },
        };
        let parsed = parse_shading(&doc, &shading, None).expect("parsed shading");
        let (width, height) = match &parsed.kind {
            ShadingKind::Sampled { width, height, .. } => (*width as usize, *height as usize),
            _ => panic!("expected a sampled shading"),
        };
        let source = parsed.source.as_ref().expect("source components");
        let source_pixels = source.pixels.as_ref().expect("source texture");
        assert_eq!(source_pixels.len(), width * height * 4);
        assert_eq!(source.stops.len(), 0);
        let relative = shading_with_policy(&parsed, 1, Bpc::Off).expect("relative");
        let converted = match &relative.kind {
            ShadingKind::Sampled { pixels, .. } => pixels.as_ref().clone(),
            _ => unreachable!(),
        };
        for (source_pixel, pixel) in source_pixels.chunks_exact(4).zip(converted.chunks_exact(4)) {
            let color = profile
                .convert_components(
                    &[
                        f32::from(source_pixel[0]) / 255.0,
                        f32::from(source_pixel[1]) / 255.0,
                        f32::from(source_pixel[2]) / 255.0,
                        f32::from(source_pixel[3]) / 255.0,
                    ],
                    1,
                    Bpc::Off,
                )
                .expect("convert");
            assert_eq!(pixel, pixel_channels(color));
        }
    }

    /// A mesh fills its source texture during the same rasterisation pass as
    /// the RGBA one, so a paint-time re-conversion follows the same
    /// subdivision and coverage.
    #[test]
    fn a_mesh_shading_reconverts_its_pixels_for_the_intent() {
        let Some(profile) = differing_cmyk_profile() else {
            return;
        };
        let mut doc = Document::new();
        let profile_bytes =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
                .map(crate::interp::tests::differing_relative)
                .expect("profile");
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile_bytes));
        let mesh = vec![
            0, 0, 0, 0, 255, 0, 0, // (0,0) magenta
            0, 255, 0, 0, 255, 0, 0, // (100,0)
            0, 255, 255, 0, 255, 0, 0, // (100,100)
            0, 0, 0, 0, 255, 0, 0, // (0,0)
            0, 255, 255, 0, 255, 0, 0, // (100,100)
            0, 0, 255, 0, 255, 0, 0, // (0,100)
        ];
        let stream = Stream::new(
            dictionary! {
                "ShadingType" => 4,
                "ColorSpace" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
                "BitsPerCoordinate" => 8,
                "BitsPerComponent" => 8,
                "BitsPerFlag" => 8,
                "Decode" => vec![
                    0.into(), 100.into(),
                    0.into(), 100.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                ],
            },
            mesh,
        );
        let parsed = parse_mesh_shading(&doc, &stream.dict, &stream, 4).expect("parsed mesh");
        let (width, height) = match &parsed.kind {
            ShadingKind::Sampled { width, height, .. } => (*width as usize, *height as usize),
            _ => panic!("expected a mesh texture"),
        };
        let source = parsed.source.as_ref().expect("source components");
        let source_pixels = source.pixels.as_ref().expect("source texture");
        assert_eq!(source_pixels.len(), width * height * 4);
        let baked = match &parsed.kind {
            ShadingKind::Sampled { pixels, .. } => pixels.as_ref().clone(),
            _ => unreachable!(),
        };
        let relative = shading_with_policy(&parsed, 1, Bpc::Off).expect("relative");
        let converted = match &relative.kind {
            ShadingKind::Sampled { pixels, .. } => pixels.as_ref().clone(),
            _ => unreachable!(),
        };
        assert_ne!(converted, baked, "the relative table changes the mesh");
        let mut changed = 0usize;
        for ((source_pixel, before), after) in source_pixels
            .chunks_exact(4)
            .zip(baked.chunks_exact(4))
            .zip(converted.chunks_exact(4))
        {
            // Uncovered texels keep the zero default; only judge painted ones.
            if source_pixel == [0, 0, 0, 0] {
                continue;
            }
            let color = profile
                .convert_components(
                    &[
                        f32::from(source_pixel[0]) / 255.0,
                        f32::from(source_pixel[1]) / 255.0,
                        f32::from(source_pixel[2]) / 255.0,
                        f32::from(source_pixel[3]) / 255.0,
                    ],
                    1,
                    Bpc::Off,
                )
                .expect("convert");
            assert_eq!(after, pixel_channels(color));
            if before != after {
                changed += 1;
            }
        }
        assert!(changed > 0, "no painted texel re-converted");
    }

    /// Types 4-7 write a CMYK component buffer in the same rasterisation
    /// pass as the RGBA texture, so a mesh inside a CMYK group blends in
    /// CMYK like a solid mark.  A magenta triangle multiplied over yellow is
    /// (0,1,1,0) -> (238,29,35); the RGB fallback would yield (237,2,0).
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_mesh() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // Three flag-0 vertices, then x, y and four 8-bit components each.
        // Two triangles make the full square, so the sample point is inside
        // whichever way the mesh row order flips.
        let mesh = vec![
            0, 0, 0, 0, 255, 0, 0, // (0,0) magenta
            0, 255, 0, 0, 255, 0, 0, // (100,0)
            0, 255, 255, 0, 255, 0, 0, // (100,100)
            0, 0, 0, 0, 255, 0, 0, // (0,0)
            0, 255, 255, 0, 255, 0, 0, // (100,100)
            0, 0, 255, 0, 255, 0, 0, // (0,100)
        ];
        let shading_id = doc.add_object(Stream::new(
            dictionary! {
                "ShadingType" => 4,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerCoordinate" => 8,
                "BitsPerComponent" => 8,
                "BitsPerFlag" => 8,
                "Decode" => vec![
                    0.into(), 100.into(),
                    0.into(), 100.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                ],
            },
            mesh,
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs /Sh1 sh".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    /// The type 6/7 path subdivides patches and fills their cubic boundary;
    /// the CMYK corners must be split with the same weights as the RGB ones
    /// so the component buffer follows that geometry.  A magenta square patch
    /// multiplied over yellow is the same red as the triangle test.
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_patch_mesh() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // One Coons patch: flag, 12 boundary points (a unit square), then the
        // four corner colours, all as 8-bit samples.
        let mut mesh = vec![0u8];
        let points = [
            (0u8, 0u8),
            (0, 84),
            (0, 168),
            (0, 255),
            (84, 255),
            (168, 255),
            (255, 255),
            (255, 168),
            (255, 84),
            (255, 0),
            (168, 0),
            (84, 0),
        ];
        for (x, y) in points {
            mesh.push(x);
            mesh.push(y);
        }
        for _ in 0..4 {
            mesh.extend_from_slice(&[0, 255, 0, 0]);
        }
        let shading_id = doc.add_object(Stream::new(
            dictionary! {
                "ShadingType" => 6,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerCoordinate" => 8,
                "BitsPerComponent" => 8,
                "BitsPerFlag" => 8,
                "Decode" => vec![
                    0.into(), 100.into(),
                    0.into(), 100.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                ],
            },
            mesh,
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs /Sh1 sh".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    #[test]
    fn a_cmyk_page_group_with_rgb_content_falls_back() {
        // A colour with no CMYK tint leaves the page drawn as before.
        let list = page_display_list(
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceCMYK" }),
            "0 0 1 rg 0 0 100 100 re f",
        );
        assert!(matches!(list.ops.as_slice(), [DrawOp::Path { .. }]));
    }
