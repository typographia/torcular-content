    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    /// A Type3 font that has its own /Resources paints its CharProcs in that
    /// dictionary: pdf.js passes 'dict.get("Resources") || resources' to the
    /// CharProc evaluator (pdf.worker.mjs, loadType3Data), and ISO 32000-1
    /// 7.8.3 makes the font's dictionary the complete list for its content.
    /// The image here is named only in the font's /Resources, so nothing but
    /// the font's own scope can resolve it.  pdfium does not paint a CharProc
    /// image from the font dictionary at all; pdf.js does, and we follow it.
    #[test]
    fn a_type3_charproc_reads_its_font_resources() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![0u8, 0, 255],
        ));
        let charproc_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 1000 0 0 1000 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                Object::Real(0.001), Object::Real(0.0), Object::Real(0.0),
                Object::Real(0.001), Object::Real(0.0), Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(charproc_id) },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![1000.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            },
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 20 Tf 20 20 Td (A) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0, y: 0.0, width: 100.0, height: 100.0, scale: 1.0, rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        // The glyph box is user (20,20)-(40,40): device (20..40, 60..80).
        let offset = (70 * pixmap.width() as usize + 30) * 4;
        let pixel = &pixmap.data()[offset..offset + 4];
        assert!(
            pixel[2] > 200 && pixel[0] < 100,
            "the font-owned image should paint inside the glyph, got {pixel:?}"
        );
    }

    /// A soft-mask form without /Resources takes the page's resources, not
    /// those of the stream that set /SMask: ISO 32000-1 7.8.3 inherits
    /// obsolete resource-less forms from the page, and pdfium builds the mask
    /// CPDF_Form with the page resources (LoadSMask,
    /// cpdf_renderstatus.cpp:1509-1511).  The mask resolves /Im1 only from
    /// the page; being opaque, an Alpha mask keeps the black square black,
    /// while an unresolvable image leaves the mask empty and the square
    /// invisible.
    #[test]
    fn a_soft_mask_form_falls_back_to_the_page_resources() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![0u8, 255, 0],
        ));
        let mask_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "ExtGState" => dictionary! {
                        "GS1" => dictionary! {
                            "Type" => "ExtGState",
                            "SMask" => dictionary! {
                                "S" => "Alpha",
                                "G" => Object::Reference(mask_id),
                            },
                        },
                    },
                },
            },
            b"/GS1 gs 0 0 100 100 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "F0" => Object::Reference(form_id),
                "Im1" => Object::Reference(image_id),
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/F0 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0, y: 0.0, width: 100.0, height: 100.0, scale: 1.0, rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        let offset = (50 * pixmap.width() as usize + 50) * 4;
        let pixel = &pixmap.data()[offset..offset + 4];
        assert!(
            pixel[0] < 10 && pixel[0] == pixel[1] && pixel[1] == pixel[2],
            "the page image should mask the square through the page scope, got {pixel:?}"
        );
    }

    /// A form that carries /Resources is authoritative: a missing category is
    /// not filled in from the page.  ISO 32000-1 7.8.3 requires the stream's
    /// dictionary to list every resource it uses and grants page inheritance
    /// only to the obsolete form-without-/Resources case; pdf.js agrees
    /// (nothing is painted).  pdfium is lenient - CPDF_Form::
    /// ChooseResourcesOfType (cpdf_form.cpp:45-59) falls back to the page's
    /// sub-dictionary for a category the form lacks, reached through
    /// CPDF_StreamContentParser::FindResourceHolder (:1357-1361) - and paints
    /// the page image.  We keep the spec answer, so this test pins "nothing";
    /// it is the reference gap recorded in docs/notes/raster-parity.md.
    #[test]
    fn a_form_resource_dictionary_is_authoritative() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![255u8, 0, 0],
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! { "Font" => dictionary! {} },
            },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "F0" => Object::Reference(form_id),
                "Im1" => Object::Reference(image_id),
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/F0 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0, y: 0.0, width: 100.0, height: 100.0, scale: 1.0, rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        let offset = (50 * pixmap.width() as usize + 50) * 4;
        let pixel = &pixmap.data()[offset..offset + 4];
        assert_eq!(
            pixel,
            [255, 255, 255, 255],
            "the form's own dictionary has no /XObject; the page image must not show"
        );
    }

    /// A form with its own /Resources resolves names against that dictionary
    /// only.  The page's /X0 image must not be found inside it, so /X0 Do
    /// runs the form's own /X0 form: pdfium picks one dictionary per form
    /// (CPDF_Form::ChooseResourcesDict, cpdf_form.cpp:32-40) instead of
    /// merging the caller's names.
    #[test]
    fn a_form_with_its_own_resources_shadows_the_callers_image() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![255u8, 0, 0],
        ));
        let inner_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {},
            },
            b"0 0 1 rg 0 0 50 50 re f".to_vec(),
        ));
        let outer_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "XObject" => dictionary! { "X0" => Object::Reference(inner_id) },
                },
            },
            b"/X0 Do".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "F0" => Object::Reference(outer_id),
                "X0" => Object::Reference(image_id),
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/F0 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0, y: 0.0, width: 100.0, height: 100.0, scale: 1.0, rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        let px = |x: usize, y: usize| {
            let offset = (y * pixmap.width() as usize + x) * 4;
            pixmap.data()[offset..offset + 4].to_vec()
        };
        // The inner form's blue square, not the page's red 1x1 image.
        assert!(
            px(25, 75)[2] > 200 && px(25, 75)[0] < 100,
            "the form's own /X0 should run, got {:?}",
            px(25, 75)
        );
    }

    /// A form's XObject scope is pushed once and popped once.  The two push
    /// sites (the cached form list and the direct run) both used to fire, so
    /// after a form returned its scope stayed on the stack and outranked the
    /// page.  Here the form declares /A0 as an image while the page declares
    /// /A0 as a form: with the leak the page-level /A0 Do saw "image" with no
    /// image data and painted nothing; the blue square proves it ran.
    #[test]
    fn a_form_scope_does_not_outlive_the_form() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![0u8, 0, 0],
        ));
        let form_zero_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "XObject" => dictionary! { "A0" => Object::Reference(image_id) },
                },
            },
            b" ".to_vec(),
        ));
        let form_a_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {},
            },
            b"0 0 1 rg 0 0 50 50 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "F0" => Object::Reference(form_zero_id),
                "A0" => Object::Reference(form_a_id),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/F0 Do /A0 Do".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        assert_eq!(
            interpreter.resource_scopes.len(),
            1,
            "the page's own scope is all that may remain"
        );
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        // User (25, 25) sits in the middle of form A's blue square.
        let offset = (75 * pixmap.width() as usize + 25) * 4;
        let pixel = &pixmap.data()[offset..offset + 4];
        assert!(
            pixel[2] > 200 && pixel[0] < 100,
            "the page-level form A0 should have painted blue, got {pixel:?}"
        );
    }
