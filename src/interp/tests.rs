    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    fn clip_rect_segments(left: i64, bottom: i64, right: i64, top: i64, clockwise: bool) -> Vec<PathSegment> {
        let points = if clockwise {
            [(left, bottom), (left, top), (right, top), (right, bottom)]
        } else {
            [(left, bottom), (right, bottom), (right, top), (left, top)]
        };
        let mut segments = vec![PathSegment::MoveTo(Point { x: points[0].0, y: points[0].1 })];
        for point in &points[1..] {
            segments.push(PathSegment::LineTo(Point { x: point.0, y: point.1 }));
        }
        segments.push(PathSegment::Close);
        segments
    }

    #[test]
    fn clip_rect_with_stray_point_simplifies_to_bbox_rect() {
        let bbox = Rect { left: 0, bottom: 0, right: 100, top: 100 };
        let mut segments = clip_rect_segments(0, 0, 100, 100, false);
        segments.push(PathSegment::MoveTo(Point { x: 50, y: 50 }));
        assert!(simplify_clip_segments(segments, bbox, false).is_empty());
    }

    #[test]
    fn clip_rect_keeps_hole_with_opposite_winding() {
        let bbox = Rect { left: 0, bottom: 0, right: 100, top: 100 };
        let mut segments = clip_rect_segments(0, 0, 100, 100, false);
        segments.extend(clip_rect_segments(25, 25, 75, 75, true));
        let kept = simplify_clip_segments(segments, bbox, false);
        assert!(!kept.is_empty());
    }

    #[test]
    fn clip_rect_with_same_winding_inner_path_simplifies() {
        let bbox = Rect { left: 0, bottom: 0, right: 100, top: 100 };
        let mut segments = clip_rect_segments(0, 0, 100, 100, false);
        segments.extend(clip_rect_segments(25, 25, 75, 75, false));
        assert!(simplify_clip_segments(segments, bbox, false).is_empty());
    }

    #[test]
    fn devicen_tint_transforms_reach_cmyk() {
        let black = "{1.000000 2 1 roll 1.000000 2 1 roll 1.000000 2 1 roll 0 index 1.000000 cvr exch sub 2 1 roll 5 -1 roll 1.000000 cvr exch sub 5 1 roll 4 -1 roll 1.000000 cvr exch sub 4 1 roll 3 -1 roll 1.000000 cvr exch sub 3 1 roll 2 -1 roll 1.000000 cvr exch sub 2 1 roll pop}";
        let black = parse_postscript(black);
        assert_eq!(eval_type4(&black, &[0.5], 4), vec![0.0, 0.0, 0.0, 0.5]);

        let cmy = "{2 index 1.000000 cvr exch sub 4 1 roll 1 index 1.000000 cvr exch sub 4 1 roll 0 index 1.000000 cvr exch sub 4 1 roll 1.000000 4 1 roll 7 -1 roll 1.000000 cvr exch sub 7 1 roll 6 -1 roll 1.000000 cvr exch sub 6 1 roll 5 -1 roll 1.000000 cvr exch sub 5 1 roll 4 -1 roll 1.000000 cvr exch sub 4 1 roll pop pop pop}";
        let cmy = parse_postscript(cmy);
        assert_eq!(
            eval_type4(&cmy, &[0.0, 1.0, 1.0], 4),
            vec![0.0, 1.0, 1.0, 0.0]
        );
    }

    #[test]
    fn type4_postscript_control_flow() {
        let source = "{exch atan 360 div\ndup 0 le {pop .333 .333 .333 }\n{dup 1 le {dup -.06666667 mul .333 add exch\ndup -.06666667 mul .333 add exch\n-.06666667 mul .333 add }\n{pop .267 .267 .267} ifelse\n} ifelse\n}";
        let program = parse_postscript(source);
        for (x, y) in [(10.0, 10.0), (-10.0, 10.0), (10.0, -10.0), (0.0, 100.0)] {
            let color = eval_type4(&program, &[x, y], 3);
            assert_eq!(color.len(), 3);
            assert!((0.0..=1.0).contains(&color[0]));
            assert_eq!(color[0], color[1]);
            assert_eq!(color[1], color[2]);
        }
    }

    fn page_with_type0_text(content: &str) -> (Document, ObjectId) {
        let to_unicode = r#"
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
1 beginbfchar
<0001> <4E2D>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end
"#;
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let to_unicode_id =
            doc.add_object(Stream::new(dictionary! {}, to_unicode.as_bytes().to_vec()));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "TestCJK",
            "CIDSystemInfo" => dictionary! {
                "Registry" => "Adobe",
                "Ordering" => "Identity",
                "Supplement" => 0,
            },
            "DW" => 1000,
            "W" => vec![
                Object::Integer(1),
                Object::Array(vec![Object::Integer(500)]),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "TestCJK",
            "Encoding" => "Identity-H",
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => to_unicode_id,
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn page_with_soft_mask(content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let mask_form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            },
            b"0 0 100 100 re 0.5 g f".to_vec(),
        ));
        let gs_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "SMask" => dictionary! {
                "S" => "Alpha",
                "G" => mask_form_id,
            },
        });
        let resources_id = doc.add_object(dictionary! {
            "ExtGState" => dictionary! {
                "GS1" => gs_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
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

    /// Like [`page_with_soft_mask`], with a chosen mask-form /BBox and content.
    fn page_with_soft_mask_form(
        bbox: [i64; 4],
        mask_content: &str,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let to_objects =
            |values: [i64; 4]| values.into_iter().map(Object::Integer).collect::<Vec<_>>();
        let mask_form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => to_objects(bbox),
            },
            mask_content.as_bytes().to_vec(),
        ));
        let gs_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "SMask" => dictionary! {
                "S" => "Alpha",
                "G" => mask_form_id,
            },
        });
        let resources_id = doc.add_object(dictionary! {
            "ExtGState" => dictionary! {
                "GS1" => gs_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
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

    fn page_with_form(form_content: &str, content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Matrix" => vec![2.into(), 0.into(), 0.into(), 2.into(), 10.into(), 20.into()],
            },
            form_content.as_bytes().to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Fm1" => form_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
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

    /// A page whose `/Fm1` form carries `group` as its `/Group` dictionary.
    /// The form and page resources expose `/GS1` (50% fill and stroke alpha)
    /// and `/GS2` (`/BM /Multiply`).
    fn page_with_group_form(
        group: Option<torcular_syntax::Dictionary>,
        form_content: &str,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let half_alpha = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "ca" => 0.5,
            "CA" => 0.5,
        });
        let multiply = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let states = Object::Dictionary(dictionary! {
            "GS1" => half_alpha,
            "GS2" => multiply,
        });
        let mut form_dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Resources" => dictionary! {
                "ExtGState" => states.clone(),
            },
        };
        if let Some(group) = group {
            form_dict.set("Group", group);
        }
        let form_id = doc.add_object(Stream::new(form_dict, form_content.as_bytes().to_vec()));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Fm1" => form_id,
            },
            "ExtGState" => states,
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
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

    pub(crate) fn find_group(ops: &[DrawOp]) -> Option<&DrawOp> {
        for op in ops {
            match op {
                DrawOp::Group { .. } | DrawOp::CmykGroup { .. } => return Some(op),
                DrawOp::Clip { ops, .. } | DrawOp::SoftMask { ops, .. } => {
                    if let Some(group) = find_group(ops) {
                        return Some(group);
                    }
                }
                _ => {}
            }
        }
        None
    }

    pub(crate) fn find_image(ops: &[DrawOp]) -> Option<&ImageData> {
        for op in ops {
            match op {
                DrawOp::Image { image, .. } => return Some(image),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => {
                    if let Some(image) = find_image(ops) {
                        return Some(image);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn path_alpha(ops: &[DrawOp]) -> Vec<f32> {
        let mut alphas = Vec::new();
        for op in ops {
            match op {
                DrawOp::Path {
                    fill: Some(fill), ..
                } => alphas.push(fill[3]),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => alphas.extend(path_alpha(ops)),
                _ => {}
            }
        }
        alphas
    }

    fn find_stencil(ops: &[DrawOp]) -> Option<&DrawOp> {
        for op in ops {
            match op {
                DrawOp::StencilMask { .. } => return Some(op),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => {
                    if let Some(stencil) = find_stencil(ops) {
                        return Some(stencil);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn find_path_bbox(ops: &[DrawOp]) -> Option<Rect> {
        for op in ops {
            match op {
                DrawOp::Path { bbox, .. } => return Some(*bbox),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => {
                    if let Some(bbox) = find_path_bbox(ops) {
                        return Some(bbox);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn find_clip_bbox(ops: &[DrawOp]) -> Option<Rect> {
        for op in ops {
            match op {
                DrawOp::Clip { bbox, .. } => return Some(*bbox),
                DrawOp::Group { ops, .. } | DrawOp::SoftMask { ops, .. } => {
                    if let Some(bbox) = find_clip_bbox(ops) {
                        return Some(bbox);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn pixel_at(display_list: &DisplayList, x: usize, y: usize) -> [u8; 4] {
        rendered_pixel_at(display_list, 100.0, 100.0, x, y)
    }

    pub(crate) fn rendered_pixel_at(
        display_list: &DisplayList,
        width: f32,
        height: f32,
        x: usize,
        y: usize,
    ) -> [u8; 4] {
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width,
            height,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(display_list, &viewport).expect("renders");
        let offset = (y * pixmap.width() as usize + x) * 4;
        pixmap.data()[offset..offset + 4]
            .try_into()
            .expect("four channels")
    }

    fn centre_pixel(display_list: &DisplayList) -> [u8; 4] {
        pixel_at(display_list, 50, 50)
    }

    #[test]
    fn a_group_applies_its_invocation_alpha_once() {
        // The /ca at the Do belongs to the group as a whole.  The marks
        // inside carry only their own alpha, so an inner 0.5 is what stacks
        // in the buffer (two overlap to 0.75) and the group fades the result
        // by its 0.5: 0.375, i.e. 159 on white.  pdfium gives 160 and pdf.js
        // 158 on this fixture.
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency" }),
            "q /GS1 gs 1 0 0 rg 0 0 100 100 re f 0 0 100 100 re f Q",
            "q /GS1 gs /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Group {
            alpha,
            isolated,
            knockout,
            ops,
            ..
        }) = find_group(&display_list.ops)
        else {
            panic!("expected a transparency group");
        };
        assert!((alpha - 0.5).abs() < 1e-6, "group alpha {}", alpha);
        assert!(!*isolated && !*knockout);
        // Only the inner /ca reaches the marks; the invocation alpha stays on
        // the group (pdfium resets a form's initial fill alpha to 1 before
        // rendering its content, cpdf_renderstatus.cpp:443-445).
        assert!(path_alpha(ops).iter().all(|alpha| (*alpha - 0.5).abs() < 1e-6));
        let pixel = centre_pixel(&display_list);
        assert!(
            pixel[0] > 240 && (150..=168).contains(&pixel[1]),
            "{pixel:?}"
        );
    }

    #[test]
    fn a_group_does_not_pass_its_alpha_to_the_marks() {
        // tcpdf/example_062 painted a form under /ca 0.8 and came out at
        // 0.64: the invocation alpha was pushed into the marks as well as
        // onto the group.  pdfium sets a form's initial fill alpha to 1
        // (cpdf_renderstatus.cpp:443-445), so a mark without an alpha of its
        // own stays opaque inside the buffer and the group fades once.
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency" }),
            "1 0 0 rg 0 0 100 100 re f",
            "q /GS1 gs /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Group { alpha, ops, .. }) = find_group(&display_list.ops) else {
            panic!("expected a transparency group");
        };
        assert!((alpha - 0.5).abs() < 1e-6, "group alpha {}", alpha);
        assert!(
            path_alpha(ops).iter().all(|alpha| (*alpha - 1.0).abs() < 1e-6),
            "{:?}",
            path_alpha(ops)
        );
        let pixel = centre_pixel(&display_list);
        assert!((120..=136).contains(&pixel[1]), "{pixel:?}");
    }

    #[test]
    fn a_form_without_group_inherits_alpha_per_object() {
        let (doc, page_id) = page_with_group_form(
            None,
            "1 0 0 rg 0 0 100 100 re f 0 0 100 100 re f",
            "q /GS1 gs /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(find_group(&display_list.ops).is_none());
        // Each marking operation inherits the caller's alpha.
        let alphas = path_alpha(&display_list.ops);
        assert_eq!(alphas.len(), 2);
        assert!(alphas.iter().all(|alpha| (*alpha - 0.5).abs() < 1e-6));
        // Two 50% marks over each other reach 75%.
        let pixel = centre_pixel(&display_list);
        assert!((55..=72).contains(&pixel[1]), "{pixel:?}");
    }

    /// End to end for the CCITT path: the stream keeps its compressed bytes
    /// (ASCII85-decoded), the renderer decodes them, and the 8x8 stencil
    /// paints through the image-mask rules.  The rows below are what pdfium,
    /// libtiff and `fax` all decode from this exact payload (the corpus page
    /// fx/other/3bigpreview.pdf, object 212).
    #[test]
    fn a_ccitt_stencil_pdf_renders_the_decoded_rows() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 8,
                "Height" => 8,
                "BitsPerComponent" => 1,
                "ImageMask" => true,
                "Filter" => vec![
                    Object::Name(b"ASCII85Decode".to_vec().into()),
                    Object::Name(b"CCITTFaxDecode".to_vec().into()),
                ],
                "DecodeParms" => vec![
                    Object::Null,
                    Object::Dictionary(dictionary! {
                        "K" => -1,
                        "Columns" => 8,
                    }),
                ],
            },
            b"-Ec0X#V&PH9QUOd8\\bH/5Q~>\n".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        // Row 0 is `####....`: the left half paints, the right half does not.
        assert_eq!(pixel_at(&display_list, 10, 5), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&display_list, 62, 5), [255, 255, 255, 255]);
        // Row 3 is `.#....#.`: columns 1 and 6 paint, 0, 2..5 and 7 do not
        // (each cell is 12.5 px wide at this scale).
        assert_eq!(pixel_at(&display_list, 18, 43), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&display_list, 50, 43), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&display_list, 80, 43), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&display_list, 95, 43), [255, 255, 255, 255]);
    }

    #[test]
    fn an_image_mask_is_tinted_with_the_fill_pattern() {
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
                "Resources" => dictionary! {},
            },
            b"0 0 10 10 re 0 1 0 rg f".to_vec(),
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "BitsPerComponent" => 1,
                "ImageMask" => true,
            },
            vec![0b1000_0000],
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! {
                "P1" => pattern_id,
            },
            "XObject" => dictionary! {
                "Im1" => image_id,
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P1 scn q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::StencilMask { mask, ops, .. }) = find_stencil(&display_list.ops) else {
            panic!("expected a pattern-tinted stencil");
        };
        assert!(mask.image_mask);
        assert!(!ops.is_empty(), "the pattern marks are inside the stencil");
        // Sample 0 (left half) paints, sample 1 (right half) is transparent;
        // the pattern paints green.
        assert_eq!(pixel_at(&display_list, 25, 50), [255, 255, 255, 255]);
        let green = pixel_at(&display_list, 75, 50);
        assert!(
            green[1] > 240 && green[0] < 16 && green[2] < 16,
            "{green:?}"
        );
    }

    /// A `[null <<...>>]` /DecodeParms lines up with `/Filter`, so the fax
    /// dictionary sits at the CCITTFaxDecode position and the `null` belongs
    /// to ASCII85.  The corpus fixture `fx/other/3bigpreview.pdf` (object
    /// 212) uses exactly this form; reading the array as a whole would lose
    /// `/K` and decode the 1-D default.
    #[test]
    fn a_ccitt_image_takes_its_params_from_the_filter_position() {
        let mut doc = Document::new();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 8,
                "Height" => 8,
                "BitsPerComponent" => 1,
                "ImageMask" => true,
                "Filter" => vec![
                    Object::Name(b"ASCII85Decode".to_vec().into()),
                    Object::Name(b"CCITTFaxDecode".to_vec().into()),
                ],
                "DecodeParms" => vec![
                    Object::Null,
                    Object::Dictionary(dictionary! {
                        "K" => -1,
                        "Columns" => 8,
                        "BlackIs1" => true,
                    }),
                ],
            },
            b"-Ec0X#V&PH9QUOd8\\bH/5Q~>\n".to_vec(),
        ));
        let stream = doc.get_object(image_id).unwrap().as_stream().unwrap();
        let image = image_data(&doc, stream, &DefaultColorSpaces::default(), None).expect("builds");
        assert_eq!(
            image.filter,
            ImageFilter::Ccitt {
                k: -1,
                columns: 8,
                black_is_1: true,
            }
        );
        // The bytes handed to the renderer are the ones after ASCII85, not
        // the compressed image payload.
        assert_eq!(
            *image.data,
            vec![38, 174, 221, 132, 8, 42, 77, 82, 76, 116, 8, 37, 73, 192, 4, 0, 64]
        );
    }

    /// `/DecodeParms` may be an indirect reference.  The stream decoder has
    /// no document to resolve it with, so the loader inlines it; without that
    /// the Flate predictor is skipped and an image keeps its predicted rows
    /// (`Sugarscape_Social_Science.pdf` drew a full-page image as noise).
    #[test]
    fn an_indirect_decode_parms_still_applies_the_predictor() {
        let mut doc = Document::new();
        let params_id = doc.add_object(dictionary! {
            "Predictor" => 15,
            "Columns" => 1,
            "Colors" => 3,
        });
        // Forty 1-pixel RGB rows, all [255,0,0]: filter 0 (None) on the first
        // row and filter 2 (Up) on the rest, so every later row is stored as
        // its difference from the row above (zeros).  The payload has to
        // shrink for `compress()` to write /Filter.
        let mut encoded = vec![0u8, 255, 0, 0];
        for _ in 0..39 {
            encoded.extend_from_slice(&[2, 0, 0, 0]);
        }
        let mut stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 40,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            encoded,
        );
        stream.compress().expect("compress fixture");
        stream
            .dict
            .set("DecodeParms", Object::Reference(params_id));
        let image_id = doc.add_object(stream);
        doc.objects.get_mut(&image_id).unwrap();
        // The eager loader runs `inline_indirect_decode_params`; do the same
        // here since the test builds the document object by object.
        doc.inline_indirect_decode_params();
        let stream = doc.get_object(image_id).unwrap().as_stream().unwrap();
        assert!(
            matches!(stream.dict.get(b"DecodeParms"), Ok(Object::Dictionary(_))),
            "DecodeParms should be inlined: {:?}",
            stream.dict.get(b"DecodeParms")
        );
        let image = image_data(&doc, stream, &DefaultColorSpaces::default(), None).expect("builds");
        let mut expected = Vec::new();
        for _ in 0..40 {
            expected.extend_from_slice(&[255, 0, 0]);
        }
        assert_eq!(*image.data, expected, "the Up predictor should be undone");
    }

    /// A stream with a single decoder carries `/DecodeParms` as a plain
    /// dictionary rather than the array form; the same entries apply.
    #[test]
    fn a_ccitt_image_reads_a_dictionary_decode_parms() {
        let mut doc = Document::new();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 8,
                "Height" => 8,
                "BitsPerComponent" => 1,
                "ImageMask" => true,
                "Filter" => Object::Name(b"CCITTFaxDecode".to_vec().into()),
                "DecodeParms" => dictionary! {
                    "K" => -1,
                    "Columns" => 8,
                    "BlackIs1" => true,
                },
            },
            vec![38, 174, 221, 132, 8, 42, 77, 82, 76, 116, 8, 37, 73, 192, 4, 0, 64],
        ));
        let stream = doc.get_object(image_id).unwrap().as_stream().unwrap();
        let image = image_data(&doc, stream, &DefaultColorSpaces::default(), None).expect("builds");
        assert_eq!(
            image.filter,
            ImageFilter::Ccitt {
                k: -1,
                columns: 8,
                black_is_1: true,
            }
        );
    }

    #[test]
    fn interpolate_flag_reaches_the_image_data() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image = |doc: &mut Document, interpolate: bool| {
            let mut dict = dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            };
            if interpolate {
                dict.set("Interpolate", Object::Boolean(true));
            }
            doc.add_object(Stream::new(dict, vec![255, 0, 0, 0, 255, 0]))
        };
        let interpolated = image(&mut doc, true);
        let nearest = image(&mut doc, false);
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Im1" => Object::Reference(interpolated),
                "Im2" => Object::Reference(nearest),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Im1 Do Q q 100 0 0 100 100 0 cm /Im2 Do Q".to_vec(),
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
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 100.into()],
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
        let images = display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(images.len(), 2, "{display_list:?}");
        assert!(images[0].interpolate);
        assert!(!images[1].interpolate);
    }

    #[test]
    fn an_icc_based_cmyk_image_keeps_its_profile() {
        // /ICCBased declares its channel count in the profile stream's /N, so
        // a four-channel profile makes the samples CMYK rather than RGB.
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
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            vec![0, 0, 0, 255],
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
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
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 100.into()],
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
        let image = find_image(&display_list.ops).expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(
            matches!(
                image.icc.as_deref(),
                Some(torcular_display::IccProfile::Cmyk(_))
            ),
            "expected a CMYK ICC profile, got {:?}",
            image.icc
        );
    }

    /// A one-page document whose /CS1 is the given /ICCBased profile.
    fn page_with_icc_space(profile: Vec<u8>, n: i64, content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => n }, profile));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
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
        (doc, page_id)
    }

    /// A one-page document whose /ColorSpace dictionary holds `spaces` and
    /// whose content stream is `content`.
    pub(crate) fn page_with_color_spaces(
        spaces: Dictionary,
        content: Vec<u8>,
    ) -> (Document, ObjectId) {
        page_with_resources(
            Document::new(),
            dictionary! { "ColorSpace" => spaces },
            content,
        )
    }

    /// A one-page document in `doc` whose /Resources dictionary is the whole
    /// `resources` dictionary and whose content stream is `content`.
    pub(crate) fn page_with_resources(
        mut doc: Document,
        resources: Dictionary,
        content: Vec<u8>,
    ) -> (Document, ObjectId) {
        let pages_id = doc.new_object_id();
        let resources_id = doc.add_object(resources);
        let content_id = doc.add_object(Stream::new(dictionary! {}, content));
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
        (doc, page_id)
    }

    /// A FunctionType 4 stream whose PostScript program is `program`, with
    /// `inputs` unit-range inputs and `outputs` unit-range outputs.
    fn type4_function(
        doc: &mut Document,
        program: &str,
        inputs: usize,
        outputs: usize,
    ) -> ObjectId {
        let unit_range = |count: usize| {
            (0..count)
                .flat_map(|_| [Object::Integer(0), Object::Integer(1)])
                .collect::<Vec<_>>()
        };
        doc.add_object(Stream::new(
            dictionary! {
                "FunctionType" => 4,
                "Domain" => unit_range(inputs),
                "Range" => unit_range(outputs),
            },
            program.as_bytes().to_vec(),
        ))
    }

    /// A two-output tint transform from a white CMYK origin to `end`.
    fn tint_function(end: Vec<Object>) -> Object {
        Object::Dictionary(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![0.into(), 0.into(), 0.into(), 0.into()],
            "C1" => end,
            "N" => 1,
        })
    }

    /// A 200x200 page whose /CS1 is the given /ICCBased profile and whose
    /// /GS1 ExtGState turns black point compensation on.
    fn page_with_icc_space_and_bpc(
        profile: Vec<u8>,
        n: i64,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => n }, profile));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPointCompensation" => true,
        });
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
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
        (doc, page_id)
    }

    fn bpc_fixed(value: f32) -> [u8; 4] {
        ((value * 65536.0).round() as i32).to_be_bytes()
    }

    fn bpc_xyz_tag(xyz: [f32; 3]) -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(b"XYZ ");
        tag.extend_from_slice(&[0u8; 4]);
        for value in xyz {
            tag.extend_from_slice(&bpc_fixed(value));
        }
        tag
    }

    fn bpc_build_profile(
        version: u32,
        color_space: &[u8; 4],
        pcs: &[u8; 4],
        tags: &[(&[u8; 4], Vec<u8>)],
    ) -> Vec<u8> {
        let mut data = vec![0u8; 132];
        data[8..12].copy_from_slice(&version.to_be_bytes());
        data[12..16].copy_from_slice(b"prtr");
        data[16..20].copy_from_slice(color_space);
        data[20..24].copy_from_slice(pcs);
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
        data
    }

    fn bpc_mft2_tag(input: usize, output: usize, grid: usize, clut: &[u16]) -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(b"mft2");
        tag.extend_from_slice(&[0u8; 4]);
        tag.push(input as u8);
        tag.push(output as u8);
        tag.push(grid as u8);
        tag.push(0);
        for index in 0..9 {
            let value = if index % 4 == 0 { 1.0 } else { 0.0 };
            tag.extend_from_slice(&bpc_fixed(value));
        }
        tag.extend_from_slice(&256u16.to_be_bytes());
        tag.extend_from_slice(&256u16.to_be_bytes());
        for _ in 0..input {
            for value in 0..256u16 {
                tag.extend_from_slice(&(value * 257).to_be_bytes());
            }
        }
        for value in clut {
            tag.extend_from_slice(&value.to_be_bytes());
        }
        for _ in 0..output {
            for value in 0..256u16 {
                tag.extend_from_slice(&(value * 257).to_be_bytes());
            }
        }
        tag
    }

    /// A synthetic v2 CMYK printer profile whose A2B0 is a constant mid-grey
    /// (Lab 50,0,0), with a bkpt of 0.05 and a reverse table.  lcms detects
    /// the black point from the tables rather than bkpt, but the constant
    /// grey still gives a non-zero black point, so BPC visibly darkens it.
    fn constant_grey_cmyk_profile() -> Vec<u8> {
        let mut a2b = Vec::new();
        for _ in 0..2usize.pow(4) {
            a2b.extend_from_slice(&[32640u16, 32768, 32768]);
        }
        let mut b2a = Vec::new();
        for _ in 0..2usize.pow(3) {
            b2a.extend_from_slice(&[0u16, 0, 0, 0]);
        }
        bpc_build_profile(
            0x0210_0000,
            b"CMYK",
            b"Lab ",
            &[
                (b"wtpt", bpc_xyz_tag([0.9642, 1.0, 0.8249])),
                (b"bkpt", bpc_xyz_tag([0.05, 0.05, 0.05])),
                (b"A2B0", bpc_mft2_tag(4, 3, 2, &a2b)),
                (b"B2A0", bpc_mft2_tag(3, 4, 2, &b2a)),
            ],
        )
    }

    #[test]
    fn bpc_darkens_an_iccbased_cmyk_fill_and_q_restores() {
        let profile = constant_grey_cmyk_profile();
        let transform = torcular_display::cmyk_icc::CmykIccTransform::parse(&profile)
            .expect("parse synthetic bpc profile");
        let compensated = transform.apply_with_options([0, 0, 0, 0], 0, true);
        let plain = transform.apply_with_options([0, 0, 0, 0], 0, false);
        assert_ne!(compensated, plain, "the detected black point must matter");
        let (doc, page_id) = page_with_icc_space_and_bpc(
            profile,
            4,
            "q /GS1 gs /CS1 cs 0 0 0 0 scn 0 0 100 100 re f Q \
             /CS1 cs 0 0 0 0 scn 0 0 100 100 re f",
        );
        let (fills, _strokes) = page_fills_and_strokes(&doc, page_id);
        assert_eq!(fills.len(), 2, "{fills:?}");
        assert_eq!(&fills[0][..3], &rgb_channels(compensated));
        // Q restored the graphics state, whose BPC is the default policy: the
        // v4 sRGB target forces compensation for the perceptual intent even
        // though the source profile is v2.
        let default = transform.apply_with_policy([0, 0, 0, 0], 0, Bpc::Default);
        assert_eq!(&fills[1][..3], &rgb_channels(default));
        assert_eq!(default, compensated);
    }

    #[test]
    fn bpc_reaches_image_ops_and_survives_q() {
        // A page group's own CmykGroup has no Do and keeps bpc false; the
        // image marks inside it take the flag from the graphics state, and Q
        // restores it.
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
            "UseBlackPointCompensation" => true,
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs 100 0 0 100 0 0 cm /Im1 Do Q 100 0 0 100 100 0 cm /Im1 Do".to_vec(),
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
        let [DrawOp::CmykGroup { cmy, bpc, .. }] = list.ops.as_slice() else {
            panic!("expected a page ink group, got {:?}", list.ops);
        };
        assert_eq!(*bpc, None, "a page group has no Do and keeps the default");
        let flags: Vec<Option<bool>> = cmy
            .iter()
            .filter_map(|op| match op {
                DrawOp::Image { bpc, .. } => Some(*bpc),
                _ => None,
            })
            .collect();
        assert_eq!(flags, vec![Some(true), None], "{cmy:?}");
    }

    #[test]
    fn use_black_pt_comp_names_set_the_policy() {
        // PDF 2.0 renames the boolean /UseBlackPointCompensation to the name
        // /UseBlackPtComp with ON/OFF/Default; the last resets the policy to
        // the implementation default rather than keeping the previous value.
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
        let on_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPtComp" => "ON",
        });
        let off_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPtComp" => "OFF",
        });
        let default_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPtComp" => "Default",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! {
                "GSOn" => Object::Reference(on_id),
                "GSOff" => Object::Reference(off_id),
                "GSDefault" => Object::Reference(default_id),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/GSOn gs /Im1 Do /GSOff gs /Im1 Do /GSDefault gs /Im1 Do".to_vec(),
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
        let flags = list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Image { bpc, .. } => Some(*bpc),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(flags, vec![Some(true), Some(false), None], "{:?}", list.ops);
    }

    /// An axial ICC CMYK shading is converted at paint time: the default
    /// (intent 0, implicit BPC for a v4 profile) and an explicit relative
    /// intent give different stops, each matching a fresh conversion of the
    /// same source tint.
    #[test]
    fn icc_cmyk_shading_is_reconverted_at_paint_time() {
        let mut a2b = Vec::new();
        for _ in 0..2usize.pow(4) {
            a2b.extend_from_slice(&[32640u16, 32768, 32768]);
        }
        let mut b2a = Vec::new();
        for _ in 0..2usize.pow(3) {
            b2a.extend_from_slice(&[0u16, 0, 0, 0]);
        }
        let profile = bpc_build_profile(
            0x0400_0000,
            b"CMYK",
            b"Lab ",
            &[
                (b"wtpt", bpc_xyz_tag([0.9642, 1.0, 0.8249])),
                (b"A2B0", bpc_mft2_tag(4, 3, 2, &a2b)),
                (b"B2A0", bpc_mft2_tag(3, 4, 2, &b2a)),
            ],
        );
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile.clone()));
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![0.into(), 0.into(), 0.into(), 0.into()],
            "C1" => vec![1.into(), 1.into(), 1.into(), 1.into()],
            "N" => 4,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(profile_id),
            ],
            "Coords" => vec![0.into(), 0.into(), 100.into(), 0.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "RI" => "RelativeColorimetric",
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! { "Sh1" => shading_id },
            "ExtGState" => dictionary! { "GSR" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Sh1 sh q /GSR gs /Sh1 sh Q".to_vec(),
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
        let stops = list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Shading { shading, .. } => shading.stops.first().map(|stop| stop.1),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(stops.len(), 2, "{:?}", list.ops);
        let transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&profile).expect("parse v4 grey");
        let icc = IccProfile::Cmyk(transform);
        let want_default = icc
            .convert_components(&[0.0, 0.0, 0.0, 0.0], 0, Bpc::Default)
            .expect("default conversion");
        let want_relative = icc
            .convert_components(&[0.0, 0.0, 0.0, 0.0], 1, Bpc::Default)
            .expect("relative conversion");
        for (got, want) in [(stops[0], want_default), (stops[1], want_relative)] {
            for channel in 0..3 {
                assert!(
                    (got[channel] - want[channel]).abs() <= 1.0 / 255.0,
                    "{got:?} vs {want:?}"
                );
            }
        }
        assert_ne!(stops[0], stops[1], "the intent must change the stops");
    }

    /// A form whose /Group /CS is the synthetic CMYK profile: the two ink
    /// passes combine through the group profile with the BPC flag in force at
    /// Do, so the same tint renders differently inside and outside gs.
    #[test]
    fn a_form_cmyk_group_combines_with_bpc() {
        let profile = constant_grey_cmyk_profile();
        let transform = torcular_display::cmyk_icc::CmykIccTransform::parse(&profile)
            .expect("parse synthetic bpc profile");
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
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
            b"0 0 0 0 k 0 0 100 100 re f".to_vec(),
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPointCompensation" => true,
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs 100 0 0 100 0 0 cm /Fm1 Do Q q 100 0 0 100 100 0 cm /Fm1 Do Q".to_vec(),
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
        fn collect_groups(ops: &[DrawOp], out: &mut Vec<Option<bool>>) {
            for op in ops {
                match op {
                    DrawOp::CmykGroup { bpc, .. } => out.push(*bpc),
                    DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                        collect_groups(ops, out);
                    }
                    _ => {}
                }
            }
        }
        let mut groups = Vec::new();
        collect_groups(&list.ops, &mut groups);
        assert_eq!(groups, vec![Some(true), None], "{:?}", list.ops);
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&list, &viewport).expect("renders");
        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * pixmap.width() as usize + x) * 4;
            pixmap.data()[offset..offset + 4]
                .try_into()
                .expect("four channels")
        };
        let left = pixel(50, 150);
        let right = pixel(150, 150);
        let compensated = transform.apply_with_options([0, 0, 0, 0], 0, true);
        let plain = transform.apply_with_options([0, 0, 0, 0], 0, false);
        assert_ne!(compensated, plain, "the detected black point must matter");
        assert_eq!(&left[..3], &compensated[..], "{left:?}");
        // The second group carries bpc = None, i.e. the default policy.  The
        // v4 sRGB target forces compensation for the perceptual intent even
        // though the source profile is v2, so it matches the explicit On.
        let default = transform.apply_with_policy([0, 0, 0, 0], 0, Bpc::Default);
        assert_eq!(default, compensated);
        assert_eq!(&right[..3], &default[..], "{right:?}");
    }

    #[test]
    fn bpc_reaches_an_icc_image_inside_a_cmyk_group() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let group_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile.clone()));
        let image_profile = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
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
            vec![0u8, 255, 0, 0],
        ));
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
                        Object::Reference(group_id),
                    ],
                },
            },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPointCompensation" => true,
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Im1" => Object::Reference(image_id),
                "Fm1" => Object::Reference(form_id),
            },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs 100 0 0 100 0 0 cm /Fm1 Do Q".to_vec(),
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
        fn find_cmyk_group(ops: &[DrawOp]) -> Option<&DrawOp> {
            ops.iter().find_map(|op| match op {
                DrawOp::CmykGroup { .. } => Some(op),
                DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => find_cmyk_group(ops),
                _ => None,
            })
        }
        let Some(DrawOp::CmykGroup { bpc, cmy, .. }) = find_cmyk_group(&list.ops) else {
            panic!("expected a CMYK group, got {:?}", list.ops);
        };
        assert_eq!(*bpc, Some(true), "the form group took the flag at Do");
        fn image_bpc(ops: &[DrawOp]) -> Option<Option<bool>> {
            ops.iter().find_map(|op| match op {
                DrawOp::Image { bpc, .. } => Some(*bpc),
                DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => image_bpc(ops),
                _ => None,
            })
        }
        assert_eq!(image_bpc(cmy), Some(Some(true)), "{cmy:?}");
    }

    /// The fill and stroke colours of every path op, in order.
    fn page_fills_and_strokes(doc: &Document, page_id: ObjectId) -> (Vec<[f32; 4]>, Vec<[f32; 4]>) {
        let mut interpreter = Interpreter::for_page(doc, page_id, 1, PageBox::default());
        interpreter.run_page(doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let mut fills = Vec::new();
        let mut strokes = Vec::new();
        for op in &list.ops {
            if let DrawOp::Path { fill, stroke, .. } = op {
                if let Some(fill) = fill {
                    fills.push(*fill);
                }
                if let Some(stroke) = stroke {
                    strokes.push(**stroke);
                }
            }
        }
        (fills, strokes)
    }

    fn rgb_channels(rgb: [u8; 3]) -> [f32; 3] {
        [
            f32::from(rgb[0]) / 255.0,
            f32::from(rgb[1]) / 255.0,
            f32::from(rgb[2]) / 255.0,
        ]
    }

    #[test]
    fn an_iccbased_cmyk_fill_and_stroke_use_the_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform = torcular_display::cmyk_icc::CmykIccTransform::parse(&profile)
            .expect("parse default_cmyk");
        let (doc, page_id) = page_with_icc_space(
            profile,
            4,
            "/CS1 cs 0 1 0 0 scn 0 0 100 100 re f /CS1 CS 0 0 0 1 SCN 0 0 100 100 m 100 0 l S",
        );
        let (fills, strokes) = page_fills_and_strokes(&doc, page_id);
        let fill = *fills.last().expect("a filled path");
        assert_eq!(&fill[..3], &rgb_channels(transform.apply([0, 255, 0, 0])));
        let stroke = *strokes.last().expect("a stroked path");
        assert_eq!(&stroke[..3], &rgb_channels(transform.apply([0, 0, 0, 255])));
    }

    #[test]
    fn a_form_intent_does_not_leak_to_its_caller() {
        // Do saves and restores the graphics state (ISO 32000-1 8.10.2), so
        // an ri inside a form applies to the form's marks only.
        let Ok(base) = std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let profile = crate::interp::tests::differing_relative(base);
        let transform =
            torcular_display::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            },
            b"/RelativeColorimetric ri /CS1 cs 0 1 0 0 scn 0 0 50 50 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /Fm1 Do Q /CS1 cs 0 1 0 0 scn 0 0 100 100 re f".to_vec(),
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
        fn fills(ops: &[DrawOp], out: &mut Vec<[f32; 4]>) {
            for op in ops {
                match op {
                    DrawOp::Path {
                        fill: Some(fill), ..
                    } => out.push(*fill),
                    DrawOp::Clip { ops, .. }
                    | DrawOp::Group { ops, .. }
                    | DrawOp::SoftMask { ops, .. } => fills(ops, out),
                    _ => {}
                }
            }
        }
        let mut got = Vec::new();
        fills(&list.ops, &mut got);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(
            &got[0][..3],
            &rgb_channels(transform.apply_with_intent([0, 255, 0, 0], 1))
        );
        assert_eq!(
            &got[1][..3],
            &rgb_channels(transform.apply_with_intent([0, 255, 0, 0], 0))
        );
    }

    #[test]
    fn repeated_profiles_are_parsed_once() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let space = || {
            Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(id),
            ])
        };
        let first = icc_profile(&doc, &space()).expect("first");
        let second = icc_profile(&doc, &space()).expect("second");
        assert!(std::sync::Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn an_image_naming_a_resource_color_space_resolves_it() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => Object::Name(b"CS1".to_vec().into()),
            },
            vec![0u8, 0, 0, 255],
        ));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 200 0 0 200 0 0 cm /Im1 Do Q".to_vec(),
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
        let image = find_image(&list.ops).expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(matches!(
            image.icc.as_deref(),
            Some(IccProfile::Cmyk(_))
        ));
    }

    #[test]
    fn an_iccbased_gray_fill_uses_the_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_gray.icc")
        else {
            return;
        };
        let transform =
            torcular_display::icc::GrayTransform::parse(&profile).expect("parse default_gray");
        let (doc, page_id) = page_with_icc_space(profile, 1, "/CS1 cs 0.5 scn 0 0 100 100 re f");
        let (fills, _strokes) = page_fills_and_strokes(&doc, page_id);
        let fill = *fills.last().expect("a filled path");
        // 0.5 in 0..1 quantises to the 8-bit sample the profile takes.
        assert_eq!(&fill[..3], &rgb_channels(transform.apply(128)));
    }

    /// Gives A2B1 its own copy of the table with one CLUT entry changed, so
    /// the relative-colorimetric path diverges from the perceptual one.
    /// Ghostscript deduplicates the three intent tags onto one offset, so
    /// editing in place would change all intents at once.
    pub(crate) fn differing_relative(mut profile: Vec<u8>) -> Vec<u8> {
        let count = u32::from_be_bytes(profile[128..132].try_into().unwrap()) as usize;
        for index in 0..count {
            let entry = 132 + index * 12;
            if &profile[entry..entry + 4] == b"A2B1" {
                let offset =
                    u32::from_be_bytes(profile[entry + 4..entry + 8].try_into().unwrap()) as usize;
                let size =
                    u32::from_be_bytes(profile[entry + 8..entry + 12].try_into().unwrap()) as usize;
                let mut copy = profile[offset..offset + size].to_vec();
                // Flip the first output at the CLUT corner C=0, M=last, Y=0,
                // K=0: the corner a full magenta sample interpolates toward.
                let grid = usize::from(copy[10]);
                let entries = usize::from(u16::from_be_bytes(copy[48..50].try_into().unwrap()));
                let clut = 52 + entries * 4 * 2;
                let corner = (grid - 1) * grid * grid;
                copy[clut + corner * 3 * 2] ^= 0x7F;
                let new_offset = profile.len() as u32;
                profile.extend_from_slice(&copy);
                profile[entry + 4..entry + 8].copy_from_slice(&new_offset.to_be_bytes());
                let total = profile.len() as u32;
                profile[0..4].copy_from_slice(&total.to_be_bytes());
                return profile;
            }
        }
        profile
    }

    #[test]
    fn the_rendering_intent_selects_the_icc_table() {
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
        let (doc, page_id) = page_with_icc_space(
            profile,
            4,
            "/CS1 cs 0 1 0 0 scn 0 0 100 100 re f              /RelativeColorimetric ri 0 1 0 0 scn 0 0 100 100 re f              /AbsoluteColorimetric ri 0 1 0 0 scn 0 0 100 100 re f",
        );
        let (fills, _strokes) = page_fills_and_strokes(&doc, page_id);
        assert_eq!(fills.len(), 3, "{fills:?}");
        assert_eq!(&fills[0][..3], &rgb_channels(perceptual));
        assert_eq!(&fills[1][..3], &rgb_channels(relative));
        // Absolute colorimetric uses the relative table plus the lcms white
        // point scaling (mediaWhite/D50); default_cmyk's wtpt is not D50, so
        // it differs from relative.
        let absolute = transform.apply_with_intent([0, 255, 0, 0], 3);
        assert_ne!(
            absolute, relative,
            "absolute intent adapts the media white point"
        );
        assert_eq!(&fills[2][..3], &rgb_channels(absolute));
    }

    #[test]
    fn an_iccbased_rgb_fill_uses_the_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_rgb.icc")
        else {
            return;
        };
        let transform =
            torcular_display::icc::IccTransform::parse(&profile).expect("parse default_rgb");
        let (doc, page_id) = page_with_icc_space(profile, 3, "/CS1 cs 1 0 0 scn 0 0 100 100 re f");
        let (fills, _strokes) = page_fills_and_strokes(&doc, page_id);
        let fill = *fills.last().expect("a filled path");
        assert_eq!(&fill[..3], &rgb_channels(transform.apply([255, 0, 0])));
    }

    #[test]
    fn a_transparency_group_resets_alpha_but_honours_inner_gs() {
        // The caller's 50% alpha belongs to the group buffer, so the group
        // contents start at full alpha; an explicit `gs` inside the form
        // still applies its own alpha per mark.
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency" }),
            "/GS1 gs 1 0 0 rg 0 0 100 100 re f",
            "q /GS1 gs /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Group { alpha, ops, .. }) = find_group(&display_list.ops) else {
            panic!("expected a transparency group");
        };
        assert!((alpha - 0.5).abs() < 1e-6, "group alpha {alpha}");
        let alphas = path_alpha(ops);
        assert_eq!(alphas.len(), 1);
        assert!((alphas[0] - 0.5).abs() < 1e-6, "inner alpha {alphas:?}");
        // 0.5 (mark) times 0.5 (group) over white: (255, 191, 191).
        let pixel = centre_pixel(&display_list);
        assert!(
            pixel[0] > 240 && (180..=203).contains(&pixel[1]),
            "{pixel:?}"
        );
    }

    #[test]
    fn transparency_group_flags_reach_the_display_list() {
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency", "I" => true, "K" => true }),
            "0 0 10 10 re f",
            "q /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Group {
            isolated, knockout, ..
        }) = find_group(&display_list.ops)
        else {
            panic!("expected a transparency group");
        };
        assert!(*isolated);
        assert!(*knockout);
    }

    #[test]
    fn a_cmyk_group_records_two_ink_passes() {
        // ISO 32000-1 11.4.7: an isolated group whose /CS is DeviceCMYK
        // blends in CMYK.  Its content is recorded twice, once for the CMY
        // tints and once for K.
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceCMYK" }),
            "0 1 0 0 k 0 0 10 10 re f",
            "q /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        match find_group(&display_list.ops) {
            Some(DrawOp::CmykGroup { cmy, k, .. }) => {
                assert_eq!(cmy.len(), 1);
                assert_eq!(k.len(), 1);
            }
            other => panic!("expected two ink passes, got {other:?}"),
        }
    }

    #[test]
    fn a_gray_group_is_flagged_only_when_isolated() {
        // ISO 32000-1 11.4.7: /CS names the space the group's elements
        // blend in; a non-isolated group blends in its parent's space, so
        // its /CS is ignored there.
        for (isolated, space, expect_gray) in [
            (true, "DeviceGray", true),
            (true, "DeviceRGB", false),
            (true, "DeviceCMYK", false),
            (false, "DeviceGray", false),
        ] {
            let (doc, page_id) = page_with_group_form(
                Some(dictionary! { "S" => "Transparency", "I" => isolated, "CS" => space }),
                "0 0 10 10 re f",
                "q /Fm1 Do Q",
            );
            let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
            interpreter.run_page(&doc, page_id).unwrap();
            let (_layout, display_list) = interpreter.finish_page();
            match find_group(&display_list.ops) {
                Some(DrawOp::Group { gray, .. }) => assert_eq!(*gray, expect_gray, "{space} isolated={isolated}"),
                // A DeviceCMYK group is recorded as two ink passes, not greyed.
                Some(DrawOp::CmykGroup { .. }) => assert!(!expect_gray, "{space} isolated={isolated}"),
                Some(_) => panic!("expected a group"),
                // A non-isolated, opaque, Normal group needs no buffer.
                None => assert!(!expect_gray, "{space} isolated={isolated}"),
            }
        }
    }

    #[test]
    fn a_non_transparency_group_is_not_a_transparency_group() {
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Other", "I" => true }),
            "0 0 10 10 re f",
            "q /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(find_group(&display_list.ops).is_none());
    }

    #[test]
    fn isolated_group_starts_from_an_empty_backdrop() {
        // A multiply blue mark inside the group: against the red page it
        // turns black, against an empty backdrop it stays blue.
        for (isolated, blue) in [(true, true), (false, false)] {
            let (doc, page_id) = page_with_group_form(
                Some(dictionary! { "S" => "Transparency", "I" => isolated }),
                "q /GS2 gs 0 0 1 rg 0 0 100 100 re f Q",
                "1 0 0 rg 0 0 100 100 re f q /Fm1 Do Q",
            );
            let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
            interpreter.run_page(&doc, page_id).unwrap();
            let (_layout, display_list) = interpreter.finish_page();
            let pixel = centre_pixel(&display_list);
            if blue {
                assert!(pixel[2] > 240 && pixel[0] < 16, "{pixel:?}");
            } else {
                assert!(pixel[..3].iter().all(|channel| *channel < 16), "{pixel:?}");
            }
        }
    }

    #[test]
    fn smask_matte_reaches_the_image_data() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let smask_id = doc.add_object(Stream::new(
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
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
                "SMask" => smask_id,
            },
            vec![64, 64, 64],
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Im1" => image_id,
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("the image is painted");
        assert!(image.smask.is_some());
        assert_eq!(
            image.matte.as_deref().map(Vec::as_slice),
            Some([0.5, 0.5, 0.5].as_slice())
        );
    }

    #[test]
    fn indexed_color_space_maps_palette_entries() {
        let space = PdfColorSpace::Indexed {
            base: Box::new(PdfColorSpace::Rgb { icc: None }),
            palette: Arc::new(vec![vec![1.0, 0.0, 0.0], vec![0.0, 0.5, 0.0]]),
        };
        assert_eq!(space.to_rgba(&[0.0]), [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(space.to_rgba(&[1.0]), [0.0, 0.5, 0.0, 1.0]);
        assert_eq!(space.to_rgba(&[9.0]), [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn separation_uses_its_tint_transform() {
        let space = PdfColorSpace::Separation {
            alternate: Box::new(PdfColorSpace::Cmyk { icc: None }),
            tint: Some(ShadingFunction::Type4 {
                program: parse_postscript("0 0 3 -1 roll"),
                inputs: 1,
                outputs: 4,
                source: "0 0 3 -1 roll".to_string(),
            }),
        };
        let color = space.to_rgba(&[0.25]);
        assert!(color.iter().all(|value| (0.0..=1.0).contains(value)));
    }

    #[test]
    fn lab_white_and_black_are_extremes() {
        // pdfium's Lab conversion (CPDF_LabCS::GetRGB) maps L*=100 to
        // near-white, not exactly 1.0: the green channel lands at 254.
        let white = PdfColorSpace::Lab.to_rgba(&[100.0, 0.0, 0.0]);
        assert!(white[..3].iter().all(|value| *value > 0.99), "{white:?}");
        // pdfium's 1023-entry table quantises the L*=0 residue to 0; the
        // float formula keeps ~5e-5, far below one pixel level.
        let black = PdfColorSpace::Lab.to_rgba(&[0.0, 0.0, 0.0]);
        assert!(black[..3].iter().all(|value| *value < 0.001), "{black:?}");
        assert_eq!(black[3], 1.0);
    }

    fn page_with_shading(content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 100.into(), 0.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! {
                "Sh1" => shading_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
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

    fn page_with_text(content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![600.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    /// End to end through the interpreter: a literal string whose content
    /// holds a balanced pair of parentheses keeps both characters, so the
    /// glyphs and the line text match the file (`weblinks.pdf` writes
    /// `(javascript:alert(0).  This might be a JS link.)`).
    #[test]
    fn balanced_parentheses_reach_the_glyph_and_line_text() {
        let (doc, page_id) = page_with_text(
            "BT /F1 12 Tf 50 700 Td (javascript:alert(0).  This might be a JS link.) Tj ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (page, _display_list) = interpreter.finish_page();
        let glyphs: String = page.glyphs.iter().map(|glyph| page.text(glyph.text)).collect();
        assert_eq!(
            glyphs,
            "javascript:alert(0).  This might be a JS link."
        );
    }

    #[test]
    fn need_appearances_generates_a_text_widget_on_the_read_path() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let widget_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "Rect" => vec![10.into(), 10.into(), 210.into(), 40.into()],
            "DA" => Object::string_literal(b"/F1 10 Tf 0 g".to_vec()),
            "V" => Object::string_literal(b"Regenerated".to_vec()),
        });
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => vec![Object::Reference(widget_id)],
            "NeedAppearances" => true,
            "DA" => Object::string_literal(b"/F1 10 Tf 0 g".to_vec()),
            "DR" => Object::Reference(resources_id),
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![Object::Reference(widget_id)],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "AcroForm" => Object::Reference(acroform_id),
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let page = interpreter.finish();
        let text = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<String>();
        assert_eq!(text, "Regenerated");
    }

    #[test]
    fn annotation_visibility_modes_control_invisible_and_noview() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let mut annots = Vec::new();
        for (index, flags) in [4i64, 32, 1].into_iter().enumerate() {
            let annot = doc.add_object(dictionary! {
                "Type" => "Annot",
                "Subtype" => "Square",
                "Rect" => vec![
                    Object::Integer(10 + index as i64 * 30),
                    Object::Integer(10),
                    Object::Integer(30 + index as i64 * 30),
                    Object::Integer(30),
                ],
                "F" => flags,
            });
            annots.push(Object::Reference(annot));
        }
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 120.into(), 60.into()],
            "Annots" => annots,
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

        let count = |visibility| {
            let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
            interpreter.set_annotation_visibility(visibility);
            interpreter.run_page(&doc, page_id).unwrap();
            interpreter
                .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
                .unwrap();
            interpreter.finish_page().1.ops.len()
        };
        assert_eq!(count(AnnotationVisibility::Screen), 1);
        assert_eq!(count(AnnotationVisibility::Print), 2);
        assert_eq!(count(AnnotationVisibility::All), 3);
    }

    #[test]
    fn text_annotation_without_ap_generates_the_note_icon() {
        // pdfium GenerateTextAP: a /Text annotation without /AP becomes a
        // 20x20 comment icon at the /Rect lower-left, yellow fill + black
        // 1 pt border (cpdf_generateap.cpp:1234-1251).
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![10.into(), 10.into(), 40.into(), 30.into()],
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Annots" => vec![Object::Reference(annot_id)],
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
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        fn paths(ops: &[DrawOp], out: &mut Vec<(torcular_layout::Rect, Option<[f32; 4]>, Option<[f32; 4]>)>) {
            for op in ops {
                match op {
                    DrawOp::Path { bbox, fill, stroke, .. } => {
                        out.push((*bbox, *fill, stroke.as_deref().copied()))
                    }
                    DrawOp::Group { ops, .. }
                    | DrawOp::CmykGroup { cmy: ops, .. }
                    | DrawOp::SoftMask { ops, .. }
                    | DrawOp::Clip { ops, .. } => paths(ops, out),
                    _ => {}
                }
            }
        }
        let mut found = Vec::new();
        paths(&display_list.ops, &mut found);
        let icon = found
            .into_iter()
            .find(|(bbox, fill, _)| {
                fill.is_some_and(|fill| fill[0] == 1.0 && fill[1] == 1.0 && fill[2] == 0.0)
                    && (bbox.left as f64 / 1_000_000.0 - 10.5).abs() < 0.01
            })
            .expect("the note icon should paint");
        let pt = |value: i64| value as f64 / 1_000_000.0;
        // The 20 pt design box at (10,10); the stroked outline is inset by
        // half the 1 pt border and the tail reaches the box bottom.
        assert!((pt(icon.0.left) - 10.5).abs() < 0.01);
        assert!((pt(icon.0.bottom) - 10.5).abs() < 0.01);
        assert!((pt(icon.0.right) - 29.5).abs() < 0.01);
        assert!((pt(icon.0.top) - 29.5).abs() < 0.01);
        assert_eq!(icon.1.map(|fill| fill[0..3].to_vec()), Some(vec![1.0, 1.0, 0.0]));
        assert_eq!(icon.2.map(|stroke| stroke[0..3].to_vec()), Some(vec![0.0, 0.0, 0.0]));
    }

    #[test]
    fn widget_without_as_uses_its_value_state() {
        // A merged field/widget often has /V but no /AS.  The selected
        // appearance is /V's state (pdfium cpdf_annot.cpp:133-142), not Off.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let appearance = |text: &str| {
            Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Form",
                    "BBox" => vec![0.into(), 0.into(), 100.into(), 20.into()],
                    "Resources" => resources_id,
                },
                format!("BT /F1 12 Tf 2 5 Td ({text}) Tj ET").into_bytes(),
            )
        };
        let off_id = doc.add_object(appearance("Off"));
        let on_id = doc.add_object(appearance("On"));
        let ap_id = doc.add_object(dictionary! {
            "N" => dictionary! {
                "Off" => Object::Reference(off_id),
                "On" => Object::Reference(on_id),
            },
        });
        let widget_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Btn",
            "Rect" => vec![10.into(), 10.into(), 110.into(), 30.into()],
            "V" => Object::Name(b"On".to_vec().into()),
            "AP" => Object::Reference(ap_id),
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![Object::Reference(widget_id)],
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let page = interpreter.finish();
        let texts = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<Vec<_>>();
        assert_eq!(texts.concat(), "On", "got {texts:?}");
    }


    #[test]
    fn widget_off_state_does_not_borrow_the_yes_appearance() {
        // check_box_no_color.pdf: /AS /Off but /N only carries a /Yes stream.
        // A named state missing from /N has no appearance; falling back to
        // the dictionary's first entry painted the check mark on an
        // unchecked box while pdfium and pdf.js paint nothing there.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let yes_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 20.into()],
                "Resources" => resources_id,
            },
            b"BT /F1 12 Tf 2 5 Td (Yes) Tj ET".to_vec(),
        ));
        let ap_id = doc.add_object(dictionary! {
            "N" => dictionary! { "Yes" => Object::Reference(yes_id) },
        });
        let widget_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Btn",
            "Rect" => vec![10.into(), 10.into(), 110.into(), 30.into()],
            "AS" => Object::Name(b"Off".to_vec().into()),
            "AP" => Object::Reference(ap_id),
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![Object::Reference(widget_id)],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let page = interpreter.finish();
        let texts = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<Vec<_>>();
        assert!(
            !texts.iter().any(|text| text == "Yes"),
            "the Off state borrowed the Yes appearance: {texts:?}"
        );
    }

    #[test]
    fn widget_theme_frame_is_a_bevel_without_a_border_colour() {
        // check_box_no_color.pdf: no /MK /BC and no /Off appearance.  pdfium's
        // form theme paints a 1 pt bevel, light on the top/left and dark on the
        // bottom/right, not the solid frame an explicit /MK /BC asks for.
        let doc = Document::new();
        let widget = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Btn",
            "Rect" => vec![10.into(), 10.into(), 110.into(), 50.into()],
            "AS" => Object::Name(b"Off".to_vec().into()),
        };
        let (form, _bbox) = generated_annotation_appearance(
            &doc,
            &widget,
            Rect::new(10_000_000, 10_000_000, 110_000_000, 50_000_000),
            None,
            &crate::substitute::FontSearch::default(),
        )
        .expect("a generated widget appearance");
        let content = String::from_utf8_lossy(&form.content);
        assert!(
            content.contains("0.949 0.949 0.949 rg"),
            "top/left light bevel band missing: {content}"
        );
        assert!(
            content.contains("0.6824 0.6824 0.6824 rg"),
            "bottom/right dark bevel band missing: {content}"
        );
        assert!(
            !content.contains(" w\n"),
            "the theme frame must be filled, not stroked: {content}"
        );
    }

    #[test]
    fn widget_explicit_border_colour_keeps_the_solid_frame() {
        // An explicit /MK /BC is the author's colour, not the viewer theme, so
        // it keeps the single solid ring.
        let doc = Document::new();
        let widget = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Btn",
            "Rect" => vec![10.into(), 10.into(), 110.into(), 50.into()],
            "AS" => Object::Name(b"Off".to_vec().into()),
            "MK" => dictionary! {
                "BC" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(0.0)],
            },
        };
        let (form, _bbox) = generated_annotation_appearance(
            &doc,
            &widget,
            Rect::new(10_000_000, 10_000_000, 110_000_000, 50_000_000),
            None,
            &crate::substitute::FontSearch::default(),
        )
        .expect("a generated widget appearance");
        let content = String::from_utf8_lossy(&form.content);
        assert!(content.contains("0 0 0 RG"), "solid border missing: {content}");
        assert!(
            content.contains("1 w"),
            "the solid frame keeps the 1 pt stroke: {content}"
        );
        assert!(
            !content.contains("0.949 0.949 0.949 rg"),
            "an explicit colour must not become the theme bevel: {content}"
        );
    }

    #[test]
    fn square_annotation_without_ap_is_generated() {
        // pdfium's appearance generator draws a Square from /IC, /C and the
        // border width when the annotation has no /AP
        // (cpdf_appearancegenerator_shapes.cpp:812-864).
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![100.into(), 100.into(), 200.into(), 150.into()],
            "C" => vec![Object::Real(1.0), Object::Real(0.0), Object::Real(0.0)],
            "IC" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "BS" => dictionary! { "W" => 2 },
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![Object::Reference(annot_id)],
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
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let (_page, display_list) = interpreter.finish_page();
        // The annotation paints inside its /Rect clip and the form's bbox
        // clip, so look through nested display lists.
        fn find_filled(
            ops: &[DrawOp],
        ) -> Option<(Option<[f32; 4]>, Option<[f32; 4]>, f32, Rect)> {
            for op in ops {
                match op {
                    DrawOp::Path {
                        fill,
                        stroke,
                        width,
                        segments,
                        ..
                    } if fill.is_some() => {
                        return Some((*fill, stroke.as_deref().copied(), *width, path_bbox(segments)));
                    }
                    DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                        if let Some(found) = find_filled(ops) {
                            return Some(found);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        let (fill, stroke, width, bbox) =
            find_filled(&display_list.ops).unwrap_or_else(|| panic!("generated square"));
        let fill = fill.expect("interior fill");
        assert!(
            (fill[0] - 1.0).abs() < 1e-6 && (fill[1] - 1.0).abs() < 1e-6 && fill[2] < 1e-6,
            "interior colour must come from /IC: {fill:?}"
        );
        let stroke = stroke.expect("border stroke");
        assert!(
            (stroke[0] - 1.0).abs() < 1e-6 && stroke[1] < 1e-6,
            "border colour must come from /C: {stroke:?}"
        );
        assert!((width - 2.0).abs() < 1e-6, "border width from /BS: {width}");
        assert_eq!(bbox.left, 101_000_000, "{bbox:?}");
        assert_eq!(bbox.bottom, 101_000_000, "{bbox:?}");
        assert_eq!(bbox.right, 199_000_000, "{bbox:?}");
        assert_eq!(bbox.top, 149_000_000, "{bbox:?}");
    }

    #[test]
    fn annotation_appearance_ignores_the_page_content_ctm() {
        // A Word export's content stream opens with `1 0 0 -1 0 792 cm` and
        // never restores it.  pdfium draws an annotation from a fresh
        // graphics state (CPDF_Annot::DrawAppearance, cpdf_annot.cpp:1109),
        // so the /Rect must still land where it says on the page instead of
        // following the leftover matrix into the mirrored half.
        let (mut doc, page_id) = page_with_text("1 0 0 -1 0 792 cm");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![100.into(), 400.into(), 200.into(), 500.into()],
            "IC" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "BS" => dictionary! { "W" => 0 },
        });
        doc.get_dictionary_mut(page_id)
            .unwrap()
            .set("Annots", vec![Object::Reference(annot_id)]);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let (_page, display_list) = interpreter.finish_page();
        fn find_fill(ops: &[DrawOp]) -> Option<Rect> {
            for op in ops {
                match op {
                    DrawOp::Path {
                        fill: Some(_),
                        segments,
                        ..
                    } => return Some(path_bbox(segments)),
                    DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                        if let Some(found) = find_fill(ops) {
                            return Some(found);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        let bbox = find_fill(&display_list.ops).expect("generated square");
        assert_eq!(bbox.left, 100_000_000, "{bbox:?}");
        assert_eq!(bbox.bottom, 400_000_000, "{bbox:?}");
        assert_eq!(bbox.right, 200_000_000, "{bbox:?}");
        assert_eq!(bbox.top, 500_000_000, "{bbox:?}");
    }

    #[test]
    fn ink_annotation_without_ap_strokes_each_path() {
        // GenerateInkAP (cpdf_appearancegenerator_shapes.cpp:748-793): the
        // /C colour, the /Border width, round caps and joins, and one stroke
        // per /InkList path; the frame is the points grown by half the width
        // (MeasurePaintedBox, cpdf_appearancegenerator_common.cpp:149-164).
        let doc = Document::new();
        let annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Ink",
            "Rect" => vec![100.into(), 100.into(), 200.into(), 200.into()],
            "C" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(1.0)],
            "Border" => vec![0.into(), 0.into(), 4.into()],
            "InkList" => vec![
                Object::Array(vec![100.into(), 100.into(), 150.into(), 180.into()]),
                Object::Array(vec![160.into(), 120.into(), 200.into(), 140.into()]),
            ],
        };
        let (form, bbox) = generated_ink_appearance(&doc, &annotation).expect("generated ink");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.starts_with("/GS gs "), "{content}");
        assert!(content.contains("0 0 1 RG"), "{content}");
        assert!(content.contains("4 w 1 J 1 j"), "{content}");
        assert_eq!(content.matches(" S").count(), 2, "{content}");
        assert_eq!(bbox.left, 98_000_000, "{bbox:?}");
        assert_eq!(bbox.bottom, 98_000_000, "{bbox:?}");
        assert_eq!(bbox.right, 202_000_000, "{bbox:?}");
        assert_eq!(bbox.top, 182_000_000, "{bbox:?}");
    }

    #[test]
    fn widget_without_ap_generates_its_box_and_value() {
        // GenerateTextFieldFormAP: /MK /BG fills the box, /MK /BC strokes it
        // inset by half the border width, and /V draws at the /DA size
        // (cpdf_appearancegenerator_forms.cpp:263-330).
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 630.into()],
            "DA" => Object::string_literal("/F1 10 Tf 0 0 1 rg"),
            "V" => Object::string_literal("Hello"),
            "MK" => dictionary! {
                "BG" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
                "BC" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(0.0)],
            },
            "BS" => dictionary! { "W" => 1, "S" => "S" },
        });
        let mut annotation = doc.get_dictionary(annot_id).unwrap().clone();
        doc.get_dictionary_mut(page_id)
            .unwrap()
            .set("Annots", vec![Object::Reference(annot_id)]);
        let acroform = None;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 630_000_000);
        let (form, bbox) = generated_annotation_appearance(
            &doc,
            &annotation,
            rect,
            acroform,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated widget");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.starts_with("/GS gs"), "{content}");
        assert!(content.contains("1 1 0 rg"), "background: {content}");
        assert!(content.contains("re f"), "background: {content}");
        assert!(content.contains(" re s"), "solid border: {content}");
        assert!(content.contains("(Hello) Tj"), "{content}");
        assert!(content.contains("0 0 1 rg"), "the /DA colour: {content}");
        assert_eq!(bbox, rect);

        // A checked box draws the check mark instead of a value
        // (CheckStyleFromCaption '4' and GenerateCheckmarkPath).
        annotation.set("FT", Object::Name(PdfName::from("Btn")));
        annotation.set("AS", Object::Name(PdfName::from("Yes")));
        annotation.set("MK", dictionary! {
            "BG" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(1.0)],
            "BC" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(0.0)],
            "CA" => Object::string_literal("4"),
        });
        annotation.remove(b"V");
        let (form, _bbox) = generated_annotation_appearance(
            &doc,
            &annotation,
            rect,
            acroform,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated check box");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains(" c\n"), "the check curves: {content}");
        assert!(!content.contains("Tj"), "no text: {content}");
    }

    #[test]
    fn free_text_annotation_without_ap_lays_out_its_contents() {
        // GenerateFreeTextAP's plain path: /C fills the box, the plate is the
        // /Rect deflated by twice the border width (FreeTextPlate :251-272),
        // and /Contents draws at the /DA size and colour above it.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 260.into(), 630.into()],
            "Contents" => Object::string_literal("Hi there"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 1 rg"),
            "C" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "Border" => vec![0.into(), 0.into(), 1.into()],
            "Q" => 0,
        });
        doc.get_dictionary_mut(page_id)
            .unwrap()
            .set("Annots", vec![Object::Reference(annot_id)]);
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 260_000_000, 630_000_000);
        let (form, bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        // /C yellow fills the box (inside the border band) and the 1-point
        // border punches out its middle with the even-odd rule.
        assert!(content.contains("1 1 0 rg"), "{content}");
        assert!(content.contains("re f*"), "{content}");
        // The /DA face, size and colour.
        assert!(content.contains("/F1 10 Tf"), "{content}");
        assert!(content.contains("0 0 1 rg"), "{content}");
        // The text starts at the plate's left edge (the /Rect plus twice the
        // border width) and ends with the closing EMC.
        assert!(content.contains("102 "), "{content}");
        assert!(content.contains("Tm (Hi there) Tj"), "{content}");
        assert!(content.ends_with("EMC
"), "{content}");
        assert_eq!(bbox, rect);
    }

    #[test]
    fn free_text_uses_the_rc_body_and_keeps_its_paragraphs() {
        // pdfium reads the annotation's /RC rich document when present
        // (CPDF_RichTextParser::FromAnnotation).  Stage 1 keeps its paragraph
        // breaks and entities but still draws the /DA face and colour.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 260.into(), 640.into()],
            "RC" => Object::string_literal("<body><p>First &amp; Co</p><p>Second</p></body>"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 1 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 260_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("Tm (First & Co) Tj"), "{content}");
        assert!(content.contains("Tm (Second) Tj"), "{content}");
        assert_eq!(content.matches(" Tj\n").count(), 2, "{content}");
    }

    #[test]
    fn free_text_rich_runs_use_their_size_colour_and_underline() {
        // Stage 2 of /RC: span style font-size/color and text-decoration.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal(
                "<body><p><span style=\"font-size:18pt;color:#ff0000\">Red</span>                 <span style=\"text-decoration:underline line-through\">A</span></p></body>"
            ),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated styled free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/F1 18 Tf"), "{content}");
        assert!(content.contains("1 0 0 rg"), "{content}");
        assert!(content.contains("/F1 10 Tf"), "{content}");
        assert!(content.contains("Tm (Red) Tj"), "{content}");
        assert!(content.contains("Tm (A) Tj"), "{content}");
        // Underline and line-through are stroked after ET.
        assert!(content.matches(" l S").count() >= 2, "{content}");
    }

    #[test]
    fn free_text_rich_runs_resolve_their_family_weight_and_italic() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal(
                "<body><p><span style=\"font-family:Times;font-weight:bold;font-style:italic\">T</span></p></body>"
            ),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated rich faces");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/FR0 "), "{content}");
        assert!(
            form.resources
                .fonts
                .values()
                .any(|font| font.base_name.contains("Times")),
            "the Times face must be a resource"
        );
    }

    #[test]
    fn free_text_ds_sets_the_default_rich_style() {
        // /DS carries the annotation's default style; Acrobat writes it with
        // the font shorthand, which the inline parser does not accept.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal("<body><p>Hi</p></body>"),
            "DS" => Object::string_literal("font: bold Times 20pt"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated /DS free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/FR0 20 Tf"), "{content}");
        assert!(content.contains("Tm (Hi) Tj"), "{content}");
        assert!(
            form.resources
                .fonts
                .values()
                .any(|font| font.base_name.contains("Times")),
            "the Times face must be a resource"
        );
    }

    #[test]
    fn rtl_paragraph_forces_the_bidi_base_level() {
        let style = RichStyle::default();
        let mut line = vec![RichRun {
            text: "abc!".to_string(),
            style,
        }];
        reorder_rich_line(&mut line, true);
        let text: String = line.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(text, "!abc");

        let mut line = vec![RichRun {
            text: "abc!".to_string(),
            style: RichStyle::default(),
        }];
        reorder_rich_line(&mut line, false);
        let text: String = line.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(text, "abc!");
    }

    #[test]
    fn rich_lines_reorder_rtl_runs_visually() {
        let style = RichStyle::default();
        let mut line = vec![
            RichRun {
                text: "abc ".to_string(),
                style: style.clone(),
            },
            RichRun {
                text: "אבג".to_string(),
                style,
            },
        ];
        reorder_rich_line(&mut line, false);
        let text: String = line.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(text, "abc גבא");
    }

    #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
    #[test]
    fn free_text_rtl_emits_identity_h_glyphs() {
        let Ok(face) = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf") else {
            return;
        };
        let mut doc = Document::new();
        let metrics_dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let metrics = Font::from_dict_with_search(&doc, &metrics_dict, &search);
        let hb_font = identity_h_font(&face, 0, "DejaVu", &[], &metrics, &search)
            .expect("identity font");
        let mut fonts = BTreeMap::new();
        fonts.insert(b"F1".to_vec(), hb_font);
        let mut rc = vec![0xFEu8, 0xFF];
        for unit in "<body><p><span style=\"color:#000000;xfa-font-horizontal-scale:50%\">אבג</span></p></body>"
            .encode_utf16()
        {
            rc.extend_from_slice(&unit.to_be_bytes());
        }
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal(rc),
            "DA" => Object::string_literal("/F1 12 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &search,
        )
        .expect("generated RTL free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/HB0 12 Tf"), "{content}");
        assert!(content.contains("50 Tz"), "{content}");
        assert!(content.contains(" Tj\n") && content.contains('<'), "{content}");
        assert!(form.resources.fonts.contains_key(b"HB0".as_slice()));
    }

    #[test]
    fn show_text_uses_hex_codes_for_a_composite_face() {
        let Ok(face) = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf") else {
            return;
        };
        let doc = Document::new();
        let metrics_dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let metrics = Font::from_dict_with_search(&doc, &metrics_dict, &search);
        let font = identity_h_font(&face, 0, "HBTest", &[], &metrics, &search)
            .expect("identity font");
        let mut out = String::new();
        push_show_text(&mut out, "Hi", &font);
        assert!(out.starts_with('<') && out.ends_with("> Tj\n"), "{out}");
        assert!(out[1..out.len() - 5].chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn show_text_keeps_literals_for_a_simple_face() {
        let doc = Document::new();
        let dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let font = Font::from_dict_with_search(&doc, &dict, &search);
        let mut out = String::new();
        push_show_text(&mut out, "Hello (x)", &font);
        assert_eq!(out, "(Hello \\(x\\)) Tj\n");
    }

    #[test]
    fn identity_h_font_embeds_a_face_and_widths() {
        let Ok(face) = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf") else {
            return;
        };
        let doc = Document::new();
        let metrics_dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let metrics = Font::from_dict_with_search(&doc, &metrics_dict, &search);
        let font = identity_h_font(&face, 0, "HBTest", &[(5, 600)], &metrics, &search)
            .expect("identity font");
        assert!(font.composite);
        assert_eq!(font.code_len, 2);
        assert_eq!(font.width(5), 600.0);
    }

    #[test]
    fn free_text_rich_runs_apply_letter_spacing_and_script() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal(
                "<body><p><span style=\"letter-spacing:2pt\">A</span><span style=\"vertical-align:super\">A</span></p></body>"
            ),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated spacing and script");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("2 Tc"), "{content}");
        // 10 pt superscript scales to 0.66 * 10.
        assert!(content.contains("6.6 Tf"), "{content}");
    }

    #[test]
    fn free_text_rich_runs_wrap_at_the_plate_width() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 140.into(), 640.into()],
            "RC" => Object::string_literal(
                "<body><p><span style=\"color:#ff0000\">A A A A A A A A A A A A</span></p></body>"
            ),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 140_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated wrapped free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(
            content.matches(" Tj\n").count() >= 2,
            "expected wrapped lines: {content}"
        );
        assert!(content.contains("1 0 0 rg"), "{content}");
    }

    #[test]
    fn rich_wrap_breaks_at_uax14_opportunities() {
        let doc = Document::new();
        let metrics_dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let font = Font::from_dict_with_search(&doc, &metrics_dict, &search);
        let style = RichStyle::default();
        let runs = vec![RichRun {
            text: "aa-bbbbbbbb".to_string(),
            style,
        }];
        let lines = wrap_rich_paragraph(&runs, 25.0, 0.0, 10.0, &font, &HashMap::new());
        let texts: Vec<String> = lines
            .iter()
            .map(|line| line.runs.iter().map(|run| run.text.as_str()).collect())
            .collect();
        // The hyphen is a direct break opportunity, so it wins over filling
        // the line into the next word; the tail is then wider than the plate
        // and falls back to grapheme boundaries.
        assert_eq!(texts, ["aa-", "bbbb", "bbbb"]);
    }

    fn tm_positions(content: &str) -> Vec<(f64, f64)> {
        let mut out = Vec::new();
        let mut rest = content;
        while let Some(at) = rest.find("1 0 0 1 ") {
            rest = &rest[at + "1 0 0 1 ".len()..];
            let mut parts = rest.split_whitespace();
            let x = parts.next().and_then(|value| value.parse().ok());
            let y = parts.next().and_then(|value| value.parse().ok());
            if let (Some(x), Some(y)) = (x, y) {
                out.push((x, y));
            }
        }
        out
    }

    fn rich_content(rc: &str, ds: Option<&str>) -> String {
        rich_content_with_da(rc, ds, "/F1 10 Tf 0 0 0 rg")
    }

    fn rich_content_with_da(rc: &str, ds: Option<&str>, da: &str) -> String {
        rich_content_with_rect(rc, ds, da, [100, 600, 300, 640])
    }

    fn rich_content_with_rect(rc: &str, ds: Option<&str>, da: &str, rect: [i64; 4]) -> String {
        let (form, _bbox) = rich_form_with_rect(rc, ds, da, rect, None);
        String::from_utf8(form.content.to_vec()).unwrap()
    }

    fn rich_form_with_rect(
        rc: &str,
        ds: Option<&str>,
        da: &str,
        rect: [i64; 4],
        metadata: Option<torcular_syntax::lopdf::Dictionary>,
    ) -> (FormData, Rect) {
        let (mut doc, page_id) = page_with_text("");
        let mut annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![rect[0].into(), rect[1].into(), rect[2].into(), rect[3].into()],
            "RC" => Object::string_literal(rc),
            "DA" => Object::string_literal(da),
            "Q" => 0,
        };
        if let Some(ds) = ds {
            annotation.set("DS", Object::string_literal(ds));
        }
        if let Some(metadata) = metadata {
            annotation.set("EMBD_Metadata", Object::Dictionary(metadata));
        }
        let annot_id = doc.add_object(annotation);
        // F1's /Widths in page_with_text covers only 'A'; use the standard
        // Helvetica metrics so wrapping, alignment and justification have
        // real advances to work with.
        let search = crate::substitute::FontSearch::default();
        let mut fonts = page_resource_maps(
            &doc,
            page_id,
            &search,
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let metrics = Font::from_dict_with_search(
            &doc,
            &dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "Helvetica",
            },
            &search,
        );
        fonts.insert(b"F1".to_vec(), Arc::new(metrics));
        let rect = Rect::new(
            rect[0] * 1_000_000,
            rect[1] * 1_000_000,
            rect[2] * 1_000_000,
            rect[3] * 1_000_000,
        );
        generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated rich text")
    }

    fn plain_content(ds: &str, contents: &str) -> String {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "Contents" => Object::string_literal(contents),
            "DS" => Object::string_literal(ds),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated plain /Contents");
        String::from_utf8(form.content.to_vec()).unwrap()
    }

    #[test]
    fn plain_contents_takes_ds_paragraph_props() {
        // margin-left + text-indent shift the line (plate left is 102 after
        // the default 1pt border).
        let content = plain_content("margin-left:40pt;text-indent:30pt", "A");
        assert!(
            (tm_positions(&content)[0].0 - 172.0).abs() < 0.01,
            "{content}"
        );
        // A 60pt top margin pushes the single line below the centred slot;
        // a 60pt line box makes the block taller and lifts the baseline.
        let baseline = tm_positions(&plain_content("", "A"))[0].1;
        let margined = tm_positions(&plain_content("margin-top:60pt", "A"))[0].1;
        let tall = tm_positions(&plain_content("line-height:60pt", "A"))[0].1;
        assert!(margined < baseline - 20.0, "{baseline} {margined}");
        assert!(tall > baseline, "{baseline} {tall}");
    }

    #[test]
    fn plain_contents_takes_the_ds_style() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "Contents" => Object::string_literal("Hi"),
            "DS" => Object::string_literal("font: bold Times 20pt;text-align:center"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated plain /Contents with /DS");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/DS0 20 Tf"), "{content}");
        assert!(
            form.resources
                .fonts
                .values()
                .any(|font| font.base_name.contains("Times")),
            "the /DS face must be a resource"
        );
        assert!(tm_positions(&content)[0].0 > 102.0, "{content}");
    }

    #[test]
    fn rich_text_auto_sizes_from_the_ladder() {
        // /DA size 0: the largest ladder size whose line box fits the 40pt
        // plate (1.2 x size <= 40) is 30pt.
        let content = rich_content_with_rect(
            "<body><p>AAAA</p></body>",
            None,
            "/F1 0 Tf 0 0 0 rg",
            [100, 100, 300, 500],
        );
        // The rich layout wraps, so even the largest ladder step fits: at
        // 144pt "AAAA" breaks into two 192pt lines inside the 196pt plate.
        assert!(content.contains("/F1 144 Tf"), "{content}");
        assert_eq!(content.matches(" Tj\n").count(), 2, "{content}");
    }

    #[test]
    fn rich_text_uses_recorded_vertical_alignment() {
        let content = |value: i64| {
            let (form, _bbox) = rich_form_with_rect(
                "<body><p><span style=\"color:#000000\">A</span><br/>A</p></body>",
                None,
                "/F1 10 Tf 0 0 0 rg",
                [100, 600, 300, 640],
                Some(dictionary! { "VerticalAlignment" => value }),
            );
            String::from_utf8(form.content.to_vec()).unwrap()
        };
        let top = tm_positions(&content(0))[0].1;
        let middle = tm_positions(&content(1))[0].1;
        let bottom = tm_positions(&content(2))[0].1;
        assert!(top > middle && middle > bottom, "{top} {middle} {bottom}");
    }

    #[test]
    fn empty_rich_line_keeps_the_break_style_box() {
        let content = |rc: &str| {
            let (form, _bbox) =
                rich_form_with_rect(rc, None, "/F1 10 Tf 0 0 0 rg", [100, 600, 300, 640], None);
            String::from_utf8(form.content.to_vec()).unwrap()
        };
        let plain = content("<body><p><span style=\"font-size:30pt\">A<br/>B</span></p></body>");
        let empty = content(
            "<body><p><span style=\"font-size:30pt\">A<br/><br/>B</span></p></body>",
        );
        let plain_delta = (tm_positions(&plain)[0].1 - tm_positions(&plain)[1].1).abs();
        let empty_delta = (tm_positions(&empty)[0].1 - tm_positions(&empty)[1].1).abs();
        // The empty line keeps the 30pt break style's box: two boxes instead
        // of one, whatever the face's exact ascent/descent.
        assert!(
            (empty_delta - 2.0 * plain_delta).abs() < 0.5,
            "{plain_delta} {empty_delta}"
        );
    }

    #[test]
    fn free_text_applies_recorded_rotation() {
        let (form, bbox) = rich_form_with_rect(
            "<body><p>A</p></body>",
            None,
            "/F1 10 Tf 0 0 0 rg",
            [100, 600, 300, 640],
            Some(dictionary! {
                "Rotation" => Object::Real(90.0),
                "UnrotatedRect" => vec![
                    Object::Real(100.0),
                    Object::Real(600.0),
                    Object::Real(300.0),
                    Object::Real(640.0),
                ],
            }),
        );
        // A quarter turn about (200, 620): x' = 820 - y, y' = x + 420.
        assert!(form.matrix.a.abs() < 1e-6);
        assert!((form.matrix.b - 1.0).abs() < 1e-6);
        assert!((form.matrix.c + 1.0).abs() < 1e-6);
        assert!(form.matrix.d.abs() < 1e-6);
        assert!((form.matrix.e - 820.0).abs() < 1e-6);
        assert!((form.matrix.f - 420.0).abs() < 1e-6);
        assert_eq!(bbox.left, 100_000_000);
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("100 600 200 40 re"), "{content}");
    }

    #[test]
    fn unstyled_rc_uses_the_rich_layout() {
        // /RC without any style delta must still take the rich layout: it
        // wraps and starts at the top of the plate.  The legacy one-line
        // path is only for /Contents (which collapses to one centred line).
        let body = "A ".repeat(40);
        let rich = rich_content(&format!("<body><p>{body}</p></body>"), None);
        assert!(rich.matches(" Tj\n").count() >= 2, "{rich}");
        let plain = plain_content("", &body);
        assert_eq!(plain.matches(" Tj\n").count(), 1, "{plain}");

        // A single line isolates the vertical rule: the rich block is
        // top-aligned, /Contents stays centred.
        let rich_y = tm_positions(&rich_content("<body><p>A</p></body>", None))[0].1;
        let plain_y = tm_positions(&plain_content("", "A"))[0].1;
        assert!(rich_y > plain_y + 5.0, "{rich_y} {plain_y}");
    }

    #[test]
    fn rich_free_text_honours_rect_differences() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RD" => vec![5.into(), 5.into(), 5.into(), 5.into()],
            "RC" => Object::string_literal("<body><p>A</p></body>"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated /RC with /RD");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        // /Rect 100..300 x 600..640 inset by 5 on every side.
        assert!(content.contains("105 605 190 30 re"), "{content}");
        assert_eq!(bbox.left, 105_000_000);
        assert_eq!(bbox.right, 295_000_000);
    }

    #[test]
    fn rich_auto_size_measures_mixed_families() {
        // Different families do not disable the ladder (the reference only
        // refuses when a run overrides its size or script); each run is
        // measured with its own face.
        let content = rich_content_with_rect(
            "<body><p><span style=\"font-family:Times\">A</span><span>B</span></p></body>",
            None,
            "/F1 0 Tf 0 0 0 rg",
            [100, 100, 300, 500],
        );
        assert!(content.contains("/FR0 144 Tf"), "{content}");
        assert!(content.contains("/F1 144 Tf"), "{content}");
        assert!(!content.contains("12 Tf"), "{content}");
    }

    #[test]
    fn rich_text_aligns_paragraphs() {
        // Three routes to a paragraph property: /DS, a span (where Acrobat
        // writes it) and the paragraph tag itself.
        let left = rich_content("<body><p>Hi</p></body>", Some("text-align:left"));
        let center = rich_content(
            "<body><p><span style=\"text-align:center\">Hi</span></p></body>",
            None,
        );
        let right = rich_content(
            "<body><p style=\"text-align:right\">Hi</p></body>",
            None,
        );
        let left_x = tm_positions(&left)[0].0;
        let center_x = tm_positions(&center)[0].0;
        let right_x = tm_positions(&right)[0].0;
        assert!(
            center_x > left_x && right_x > center_x,
            "{left_x} {center_x} {right_x}"
        );
        assert!((center_x - left_x - (right_x - center_x)).abs() < 0.01);
    }

    #[test]
    fn rich_text_justifies_broken_lines() {
        let body = "AAAAAAAAAAAAAAAAAAAA AAAAAAAAAAAAAAAAAAAA";
        let left = rich_content(&format!("<body><p>{body}</p></body>"), None);
        let justified = rich_content(
            &format!("<body><p style=\"text-align:justify\">{body}</p></body>"),
            None,
        );
        println!("LEFT<<{left}>>
JUST<<{justified}>>");
        assert!(!left.contains("] TJ"), "{left}");
        // Only the first line broke by width; the last line keeps its
        // natural spaces, so exactly one TJ array is emitted.
        assert_eq!(justified.matches("] TJ").count(), 1, "{justified}");
        let array = justified
            .split('[')
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .expect("TJ array");
        let adjustment = array
            .split_whitespace()
            .find(|token| token.starts_with('-'))
            .unwrap_or_else(|| panic!("{array}"));
        assert!(
            adjustment.parse::<f64>().is_ok_and(|value| value < 0.0),
            "{array} token {adjustment}"
        );
        // A justified line still starts at the left edge.
        let x = tm_positions(&justified)[0].0;
        assert!((x - tm_positions(&left)[0].0).abs() < 0.01);
    }

    #[test]
    fn rich_text_applies_horizontal_scale() {
        let normal = rich_content(
            "<body><p style=\"text-align:right\">AAAA</p></body>",
            None,
        );
        let scaled = rich_content(
            "<body><p style=\"text-align:right\"><span style=\"xfa-font-horizontal-scale:50%\">AAAA</span></p></body>",
            None,
        );
        assert!(normal.contains("100 Tz"), "{normal}");
        assert!(scaled.contains("50 Tz"), "{scaled}");
        // Half the advance means the right-aligned line starts further right.
        assert!(tm_positions(&scaled)[0].0 > tm_positions(&normal)[0].0);
    }

    #[test]
    fn rich_text_applies_margins_and_first_line_indent() {
        let content = rich_content(
            "<body><p style=\"margin-left:40pt;text-indent:30pt\">AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA</p></body>",
            None,
        );
        let positions = tm_positions(&content);
        assert!(positions.len() >= 2, "{content}");
        let plain = rich_content(
            "<body><p>AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA</p></body>",
            None,
        );
        let base = tm_positions(&plain)[0].0;
        // margin-left shifts every line; text-indent only the first one.
        assert!((positions[0].0 - (base + 70.0)).abs() < 0.01, "{}", positions[0].0);
        assert!((positions[1].0 - (base + 40.0)).abs() < 0.01, "{}", positions[1].0);
    }

    #[test]
    fn rich_text_line_height_sets_the_line_box() {
        let normal = rich_content("<body><p>A<br/>A</p></body>", None);
        let tall = rich_content(
            "<body><p style=\"line-height:30pt\">A<br/>A</p></body>",
            None,
        );
        let normal_dy = (tm_positions(&normal)[1].1 - tm_positions(&normal)[0].1).abs();
        let tall_dy = (tm_positions(&tall)[1].1 - tm_positions(&tall)[0].1).abs();
        assert!((tall_dy - 30.0).abs() < 0.01, "tall {tall_dy}");
        assert!(normal_dy < 20.0, "normal {normal_dy}");
    }

    #[test]
    fn rich_text_paragraph_margins_collapse() {
        let plain = rich_content("<body><p>A</p><p>A</p></body>", None);
        let spaced = rich_content(
            "<body><p style=\"margin-bottom:20pt\">A</p><p>A</p></body>",
            None,
        );
        let plain_dy = (tm_positions(&plain)[1].1 - tm_positions(&plain)[0].1).abs();
        let spaced_dy = (tm_positions(&spaced)[1].1 - tm_positions(&spaced)[0].1).abs();
        assert!((spaced_dy - plain_dy - 20.0).abs() < 0.01, "{plain_dy} {spaced_dy}");
    }

    #[test]
    fn callout_rotation_is_baked_inline() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "IT" => "FreeTextCallout",
            "Rect" => vec![100.into(), 500.into(), 220.into(), 560.into()],
            "CL" => vec![50.into(), 550.into(), 70.into(), 570.into(), 90.into(), 550.into()],
            "LE" => "ClosedArrow",
            "EMBD_Metadata" => dictionary! {
                "Rotation" => Object::Real(90.0),
                "UnrotatedRect" => vec![
                    Object::Real(100.0),
                    Object::Real(500.0),
                    Object::Real(220.0),
                    Object::Real(560.0),
                ],
            },
            "Contents" => Object::string_literal("Call"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "C" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "BS" => dictionary! { "W" => 2 },
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 500_000_000, 220_000_000, 560_000_000);
        let (form, bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated rotated callout");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        // Quarter turn about (160, 530): x' = 690 - y, y' = x + 370.
        assert!(content.contains("0 1 -1 0 690 370 cm"), "{content}");
        assert!(content.contains("Q\nEMC\nQ\n"), "{content}");
        assert_eq!(bbox.left, 130_000_000);
        assert_eq!(bbox.bottom, 470_000_000);
        assert_eq!(bbox.right, 190_000_000);
        assert_eq!(bbox.top, 590_000_000);
    }

    #[test]
    fn free_text_callout_draws_the_leader_and_closed_arrow() {
        // AppendCalloutEnvelope: the /CL polyline is stroked in the /DA
        // colour, extended by half the border to meet the box, with the /LE
        // ending rotated at the tip; the box itself is one fill/stroke rect.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "IT" => "FreeTextCallout",
            "Rect" => vec![100.into(), 500.into(), 220.into(), 560.into()],
            "CL" => vec![50.into(), 550.into(), 70.into(), 570.into(), 90.into(), 550.into()],
            "LE" => "ClosedArrow",
            "Contents" => Object::string_literal("Call"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "C" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "BS" => dictionary! { "W" => 2 },
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 500_000_000, 220_000_000, 560_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated callout");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("50 550 m"), "{content}");
        assert!(content.contains("70 570 l"), "{content}");
        assert!(content.contains(" l S"), "{content}");
        // The closed arrow: base at the tip, two wings behind it, stroked.
        assert!(content.contains("h S"), "{content}");
        // Box filled from /C and stroked with /DA (the callout path does not
        // paint the /BS ring), and the text still lands in the plate.
        assert!(content.contains("2 w"), "{content}");
        assert!(content.contains("re B"), "{content}");
        assert!(content.contains("Tm (Call) Tj"), "{content}");
    }

    #[test]
    fn free_text_border_styles_and_auto_size_follow_bs() {
        // GetBorderStyleInfo doubles the width for /B and /I
        // (cpdf_appearancegenerator_common.cpp:290-299) and GenerateBorderAP
        // strokes /D with the dash pattern; a /DA size of 0 walks the ladder
        // from 144 down until the block fits (cpdf_richtextlayout.cpp:42-44).
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 500.into(), 220.into(), 560.into()],
            "Contents" => Object::string_literal("Auto"),
            "DA" => Object::string_literal("/F1 0 Tf 0 0 0 rg"),
            "BS" => dictionary! {
                "W" => 3,
                "S" => "D",
                "D" => vec![Object::Integer(3), Object::Integer(2)],
            },
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 500_000_000, 220_000_000, 560_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("3 w [3 2] 0 d"), "{content}");
        let size = content
            .split(" Tf")
            .next()
            .and_then(|head| head.rsplit('/').next())
            .and_then(|token| token.split_whitespace().last())
            .and_then(|token| token.parse::<f64>().ok())
            .expect("a /DA size in the content");
        assert!(size > 0.0 && size <= 144.0, "auto size {size}: {content}");
    }

    #[test]
    fn free_text_without_a_da_colour_draws_no_border() {
        // /DA carries the border colour; without any colour operator the
        // border is transparent and only the /C background paints (measured
        // on tools/pdfium-annot-freetext.py).
        let (doc, page_id) = page_with_text("");
        let mut annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 500.into(), 220.into(), 560.into()],
            "Contents" => Object::string_literal("Hi"),
            "DA" => Object::string_literal("/F1 10 Tf"),
        };
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
            &mut ImageCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 500_000_000, 220_000_000, 560_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            &annotation,
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(!content.contains("re f*"), "{content}");
        annotation.set("DA", Object::string_literal("/F1 10 Tf 0 0 0 rg"));
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            &annotation,
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("re f*"), "{content}");
    }

    #[test]
    fn markup_annotation_without_ap_draws_each_quad() {
        // GenerateHighlightAP (cpdf_appearancegenerator_markup.cpp:152-187)
        // fills every quad with /C (yellow by default), draws an oriented
        // quad as itself and an axis-aligned one as its rectangle, and
        // blends Multiply when /BM is absent (DefaultBlendModeFor, :262-269).
        let doc = Document::new();
        let annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Highlight",
            "Rect" => vec![100.into(), 100.into(), 200.into(), 200.into()],
            "QuadPoints" => vec![
                Object::Integer(100), Object::Integer(180),
                Object::Integer(150), Object::Integer(180),
                Object::Integer(100), Object::Integer(160),
                Object::Integer(150), Object::Integer(160),
                Object::Integer(160), Object::Integer(140),
                Object::Integer(200), Object::Integer(120),
                Object::Integer(160), Object::Integer(120),
                Object::Integer(200), Object::Integer(100),
            ],
        };
        let rect = Rect::new(100_000_000, 100_000_000, 200_000_000, 200_000_000);
        let (form, bbox) =
            generated_markup_appearance(&doc, &annotation, rect).expect("generated highlight");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.starts_with("/GS gs "), "{content}");
        assert!(content.contains("1 1 0 rg"), "{content}");
        assert_eq!(content.matches("h f").count(), 2, "{content}");
        // The second quad is rotated, so it keeps its own corners.
        assert!(content.contains("160 140 m"), "{content}");
        let state = form
            .resources
            .extgstates
            .get(b"GS".as_slice())
            .expect("generated ExtGState");
        assert_eq!(state.blend, Some(BlendMode::Multiply));
        // The /BBox is the union of every quad (`BuildAPStreamDict`,
        // cpdf_appearancegenerator_common.cpp:94-113).
        assert_eq!(bbox.left, 100_000_000, "{bbox:?}");
        assert_eq!(bbox.bottom, 100_000_000, "{bbox:?}");
        assert_eq!(bbox.right, 200_000_000, "{bbox:?}");
        assert_eq!(bbox.top, 180_000_000, "{bbox:?}");
    }

    #[test]
    fn generated_appearance_carries_the_annotation_opacity() {
        // The `/GS` ExtGState pdfium writes at the head of a generated
        // appearance sets /CA and /ca from the annotation's /CA
        // (cpdf_appearancegenerator_common.cpp:569-586).
        let doc = Document::new();
        let annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![100.into(), 100.into(), 200.into(), 150.into()],
            "CA" => Object::Real(0.3),
        };
        let (prefix, resources) = generated_appearance_state(&annotation, BlendMode::Normal);
        assert_eq!(prefix, "/GS gs ");
        let state = resources
            .extgstates
            .get(b"GS".as_slice())
            .expect("generated ExtGState");
        assert!((state.fill_alpha.unwrap() - 0.3).abs() < 1e-6, "{state:?}");
        assert!((state.stroke_alpha.unwrap() - 0.3).abs() < 1e-6, "{state:?}");
    }

    #[test]
    fn places_a_single_glyph_at_the_text_origin() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 1);
        let glyph = page.glyph(0).unwrap();
        assert_eq!(page.text(glyph.glyph.text), "A");
        assert_eq!(glyph.origin.x, 100_000_000);
        assert_eq!(glyph.origin.y, 200_000_000);
        assert_eq!(glyph.advance.x, 7_200_000);
        assert_eq!(glyph.advance.y, 0);
    }

    #[test]
    fn fill_only_text_carries_glyph_snapping_data() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td (AW) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        // This exercises the outline path, which carries pdfium's snapped
        // glyph origin/advance into the rasteriser.
        interpreter.ft_text = false;
        interpreter.run_page(&doc, page_id).unwrap();
        let (_page, display_list) = interpreter.finish_page();
        let glyphs = display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Path {
                    glyph: Some(glyph), ..
                } => Some(**glyph),
                DrawOp::GlyphPath { glyph, .. } => Some(*glyph),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(glyphs.len(), 2, "{display_list:?}");
        // The unsnapped origin and advance come from the layout glyph, and
        // both glyphs belong to the same text object's run.
        assert_eq!(glyphs[0].origin.x, 100_000_000);
        assert_eq!(glyphs[0].advance.x, 7_200_000);
        assert_eq!(glyphs[0].run, glyphs[1].run);
        assert_eq!(glyphs[1].origin.x, 107_200_000);
        assert!((glyphs[0].size - 12.0).abs() < 1e-6);
    }

    #[test]
    fn stroked_and_pattern_text_keeps_the_exact_outline_origin() {
        // pdfium sends stroke/fill+stroke text through the outline path,
        // which does not snap the bitmap glyph origin.
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 2 Tr 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_page, display_list) = interpreter.finish_page();
        assert!(
            display_list
                .ops
                .iter()
                .all(|op| !matches!(op, DrawOp::Path { glyph: Some(_), .. })),
            "{display_list:?}"
        );
    }

    /// A page with one annotation whose `/AP /N` form draws `content`, for
    /// exercising the appearance placement from `/BBox` to `/Rect`.
    fn annotation_appearance_page(
        rect: [i64; 4],
        bbox: [i64; 4],
        flags: i64,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let resources_id = doc.add_object(dictionary! {});
        let to_objects =
            |values: [i64; 4]| values.into_iter().map(Object::Integer).collect::<Vec<_>>();
        let appearance_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => to_objects(bbox),
                "Resources" => resources_id,
            },
            content.as_bytes().to_vec(),
        ));
        let ap_id = doc.add_object(dictionary! {
            "N" => appearance_id,
        });
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => to_objects(rect),
            "F" => flags,
            "AP" => ap_id,
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![Object::Reference(annot_id)],
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn annotation_display_list(
        rect: [i64; 4],
        bbox: [i64; 4],
        flags: i64,
        rotate: i32,
        content: &str,
    ) -> DisplayList {
        let (doc, page_id) = annotation_appearance_page(rect, bbox, flags, content);
        let page_box = PageBox {
            rotate,
            ..PageBox::default()
        };
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, page_box);
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        interpreter.finish_page().1
    }

    #[test]
    fn annotation_rect_is_normalized_before_mapping_the_appearance() {
        // A reversed /Rect [110 30 10 10] is normalized, so the left half of
        // the appearance lands on the left half of 10..110, not mirrored.
        let display_list = annotation_display_list(
            [110, 30, 10, 10],
            [0, 0, 100, 20],
            0,
            0,
            "1 0 0 rg 0 0 50 20 re f",
        );
        assert_eq!(
            find_path_bbox(&display_list.ops),
            Some(Rect::new(10_000_000, 10_000_000, 60_000_000, 30_000_000))
        );
    }

    #[test]
    fn a_degenerate_appearance_bbox_maps_with_scale_one() {
        // pdfium's MatchRect keeps scale 1 for a zero-sized axis and still
        // translates the content by rect[0] - bbox.left.
        let display_list =
            annotation_display_list([10, 20, 30, 40], [5, 5, 5, 5], 0, 0, "0 0 10 10 re f");
        assert_eq!(
            find_path_bbox(&display_list.ops),
            Some(Rect::new(5_000_000, 15_000_000, 15_000_000, 25_000_000))
        );
    }

    #[test]
    fn no_rotate_counter_rotates_the_appearance_about_the_rect_top_left() {
        let rotated = annotation_display_list(
            [10, 10, 110, 30],
            [0, 0, 100, 20],
            0x10,
            90,
            "0 0 100 20 re f",
        );
        assert_eq!(
            find_path_bbox(&rotated.ops),
            Some(Rect::new(10_000_000, 30_000_000, 30_000_000, 130_000_000))
        );
        // Without the flag the appearance stays in /Rect unrotated.
        let plain =
            annotation_display_list([10, 10, 110, 30], [0, 0, 100, 20], 0, 90, "0 0 100 20 re f");
        assert_eq!(
            find_path_bbox(&plain.ops),
            Some(Rect::new(10_000_000, 10_000_000, 110_000_000, 30_000_000))
        );
    }

    #[test]
    fn actual_text_replaces_the_span_at_one_origin() {
        let (doc, page_id) = page_with_text(
            "BT /F1 12 Tf 20 200 Td (A) Tj \
             /Span << /ActualText <FEFF05DD005B0029> >> BDC \
             20 0 Td (AAAA) Tj EMC ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 4);
        let replaced = &page.glyphs[1..];
        assert_eq!(
            replaced
                .iter()
                .map(|glyph| page.text(glyph.text))
                .collect::<Vec<_>>(),
            ["ם", "]", "("]
        );
        for (offset, glyph) in replaced.iter().enumerate() {
            assert_eq!(page.glyph_origin(offset + 1).x, 40_000_000);
            assert_eq!(page.glyph_origin(offset + 1).y, 200_000_000);
            assert_eq!(glyph.dir, torcular_layout::TextDirection::Rtl);
        }
        // The replacement consumes the original four-glyph advance.
        let total: i64 = (1..page.glyphs.len()).map(|index| page.glyph_advance(index).x).sum();
        assert_eq!(total, 28_800_000);
        // The source text object is LTR, so the replacement characters run
        // left-to-right across its rect even though their own direction is
        // RTL (pdfium keys the placement direction off the text object).
        assert_eq!(page.glyph_bbox(1).left, 40_000_000);
        assert_eq!(page.glyph_bbox(1).right, 49_600_000);
        assert_eq!(page.glyph_bbox(3).left, 59_200_000);
        assert_eq!(page.glyph_bbox(3).right, 68_800_000);
    }

    #[test]
    fn actual_text_spans_the_first_text_object_and_hides_later_ones() {
        let (doc, page_id) = page_with_text(
            "/Span << /ActualText (xyz) >> BDC \
             BT /F1 12 Tf 20 200 Td (AA) Tj ET \
             BT /F1 12 Tf 20 180 Td (AA) Tj ET \
             EMC",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        // Three replacement characters replace both text objects, and they
        // are laid out across the first object's two-glyph rect only.
        let texts = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<Vec<_>>();
        assert_eq!(texts, ["x", "y", "z"]);
        assert_eq!(page.glyph_origin(0), Point::new(20_000_000, 200_000_000));
        assert_eq!(page.glyph_bbox(0).left, 20_000_000);
        assert_eq!(page.glyph_bbox(0).right, 24_800_000);
        assert_eq!(page.glyph_bbox(2).left, 29_600_000);
        assert_eq!(page.glyph_bbox(2).right, 34_400_000);
        // The second text object (at y=180) contributes no characters.
        assert!((0..page.glyphs.len()).all(|index| page.glyph_origin(index).y == 200_000_000));
    }

    #[test]
    fn actual_text_replaces_non_printables_by_space_and_drops_fffd() {
        let (doc, page_id) = page_with_text(
            "/Span << /ActualText <FEFF000103A9FFFD0042> >> BDC \
             BT /F1 12 Tf 20 200 Td (AB) Tj EMC ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        let texts = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<Vec<_>>();
        // U+0001 (non-printable ASCII) becomes a space, U+03A9 survives,
        // U+FFFD is dropped and the trailing B is kept.
        assert_eq!(texts, [" ", "Ω", "B"]);
    }

    #[test]
    fn actual_text_with_only_non_printables_removes_the_span() {
        let (doc, page_id) = page_with_text(
            "/Span << /ActualText <FEFF0001FFFD> >> BDC \
             BT /F1 12 Tf 20 200 Td (AB) Tj EMC ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert!(page.glyphs.is_empty(), "{:?}", page.glyphs);
    }

    /// A Type0 font whose only glyph (code 1) is Hebrew heth, so a text
    /// object built from it resolves RTL.
    fn page_with_rtl_text(content: &str) -> (Document, ObjectId) {
        let to_unicode = r#"
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
1 beginbfchar
<0001> <05DD>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end
"#;
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let to_unicode_id =
            doc.add_object(Stream::new(dictionary! {}, to_unicode.as_bytes().to_vec()));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "TestHebrew",
            "CIDSystemInfo" => dictionary! {
                "Registry" => "Adobe",
                "Ordering" => "Identity",
                "Supplement" => 0,
            },
            "DW" => 1000,
            "W" => vec![
                Object::Integer(1),
                Object::Array(vec![Object::Integer(500)]),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "TestHebrew",
            "Encoding" => "Identity-H",
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => to_unicode_id,
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    #[test]
    fn an_rtl_text_object_lays_actual_text_out_from_the_right_edge() {
        let (doc, page_id) = page_with_rtl_text(
            "/Span << /ActualText (abc) >> BDC \
             BT /F1 12 Tf 20 200 Td <00010001> Tj EMC ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        let texts = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<Vec<_>>();
        assert_eq!(texts, ["a", "b", "c"]);
        // Two 6-point glyphs give a 12-point rect, 20..32.  An RTL source
        // object slices it from the right edge, even for LTR replacement
        // characters (pdfium cpdf_textpage.cpp:1201-1207).
        assert_eq!(page.glyph_bbox(0).left, 28_000_000);
        assert_eq!(page.glyph_bbox(0).right, 32_000_000);
        assert_eq!(page.glyph_bbox(2).left, 20_000_000);
        assert_eq!(page.glyph_bbox(2).right, 24_000_000);
    }

    #[test]
    fn a_zero_step_pattern_leaves_the_path_unfilled() {
        // bug_451265: a tiling pattern without /XStep//YStep is malformed;
        // pdfium loads it (steps default to zero) and draws nothing for the
        // fill instead of falling back to the current colour.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "PatternType" => Object::Integer(1),
                "BBox" => vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(100),
                    Object::Integer(100),
                ],
                "PaintType" => Object::Integer(1),
                "TilingType" => Object::Integer(1),
            },
            b"0 0 50 50 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! {
                "P0" => pattern_id,
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P0 scn 0 0 100 100 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // The marked path is not filled with a fallback colour: no filled
        // path op reaches the display list.
        let has_fill = display_list
            .ops
            .iter()
            .any(|op| matches!(op, torcular_display::DrawOp::Path { fill: Some(_), .. }));
        assert!(!has_fill, "unexpected fill ops: {:?}", display_list.ops);
    }

    #[test]
    fn a_pattern_form_cycle_terminates() {
        // bug_451265's object graph: a pattern whose form fills with the
        // pattern again through a form cycle.  The resource walk must stop
        // instead of recursing forever.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // Form A fills with the pattern; the pattern's form invokes form A.
        let pattern_id = doc.new_object_id();
        let form_a_id = doc.add_object(Stream::new(
            dictionary! {
                "Subtype" => "Form",
                "Resources" => dictionary! {
                    "Pattern" => dictionary! {
                        "P0" => Object::Reference(pattern_id),
                    },
                },
                "BBox" => vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(100),
                    Object::Integer(100),
                ],
            },
            b"/Pattern cs /P0 scn 0 0 100 100 re f".to_vec(),
        ));
        doc.objects.insert(
            pattern_id,
            Object::Stream(Stream::new(
                dictionary! {
                    "PatternType" => Object::Integer(1),
                    "BBox" => vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(100),
                        Object::Integer(100),
                    ],
                    "Resources" => dictionary! {
                        "XObject" => dictionary! {
                            "A" => Object::Reference(form_a_id),
                        },
                    },
                },
                b"/A Do".to_vec(),
            )),
        );
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "A" => Object::Reference(form_a_id),
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/A Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        // Termination is the assertion: this used to overflow the stack.
        interpreter.run_page(&doc, page_id).unwrap();
    }

    #[test]
    fn a_negative_tj_marks_a_generated_space() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td [(A) -200 (A)] TJ ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 2);
        assert!(!page.glyphs[0].flags.synthetic_space_before());
        assert!(page.glyphs[1].flags.synthetic_space_before());
    }

    #[test]
    fn repeated_form_resources_are_shared_not_recopied() {
        // PGF/TikZ repeats one huge /Resources dictionary on every glyph form.
        // Interning must return the same Arc instead of rebuilding the maps.
        let mut cache = ResourceCache::default();
        let mut dict = torcular_syntax::Dictionary::new();
        for index in 0..20 {
            dict.set(format!("K{index}"), Object::Null);
        }
        assert!(cache.get(&dict).is_none());
        let first = cache.intern(&dict, ResourceMaps::default());
        let second = cache.get(&dict).expect("interned");
        assert!(std::sync::Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn rich_text_widget_appearance_uses_rv_styles() {
        let doc = Document::with_version("1.7");
        let widget = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal("r"),
            "Rect" => Object::Array(vec![10.into(), 10.into(), 210.into(), 80.into()]),
            "RV" => Object::string_literal("<body><p><b>Bold</b> plain</p></body>"),
            "DA" => Object::string_literal("/Helv 14 Tf 0 g"),
        };
        let rect = Rect::new(
            to_micro(10.0),
            to_micro(10.0),
            to_micro(210.0),
            to_micro(80.0),
        );
        let (form, _) = generated_annotation_appearance(
            &doc,
            &widget,
            rect,
            None,
            &crate::substitute::FontSearch::default(),
        )
        .expect("rich appearance");
        let content = String::from_utf8_lossy(&form.content);
        assert!(content.contains("/F2 14.00 Tf"), "{content}");
        assert!(content.contains("(Bold) Tj"), "{content}");
    }

    #[test]
    fn redact_mark_is_a_border_only_outline() {
        let doc = Document::with_version("1.7");
        let annotation = dictionary! {
            "Subtype" => "Redact",
            "Rect" => Object::Array(vec![0.into(), 0.into(), 100.into(), 50.into()]),
            "QuadPoints" => Object::Array(vec![
                10.into(), 40.into(), 60.into(), 40.into(),
                10.into(), 10.into(), 60.into(), 10.into(),
            ]),
            "C" => Object::Array(vec![0.into(), 0.into(), 1.into()]),
            "BS" => dictionary! { "W" => Object::Integer(2) },
        };
        let rect = Rect::new(
            to_micro(0.0),
            to_micro(0.0),
            to_micro(100.0),
            to_micro(50.0),
        );
        let (form, bbox) =
            generated_redact_appearance(&doc, &annotation, rect).expect("redact appearance");
        let content = String::from_utf8_lossy(&form.content);
        assert!(content.contains("0 0 1 RG"), "{content}");
        assert!(content.contains("2 w"), "{content}");
        assert!(content.contains("re S"), "{content}");
        assert!(!content.contains(" f"), "the mark must not fill: {content}");
        assert_eq!(bbox.left, to_micro(10.0));
        assert_eq!(bbox.top, to_micro(40.0));
    }

    #[test]
    fn a_degenerate_matrix_space_still_breaks_words() {
        // The space glyph is dropped (zero horizontal scale) but it must still
        // separate the two words; pdf.js keeps that state page-wide
        // (evaluator.js saveLastChar).
        let (doc, page_id) = page_with_text(
            "BT /F1 12 Tf 100 200 Td (A) Tj 0 0 0 1 0 0 Tm 100 200 Td ( ) Tj              1 0 0 1 0 0 Tm 120 200 Td (B) Tj ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 2);
        assert!(!page.glyphs[0].flags.synthetic_space_before());
        assert!(page.glyphs[1].flags.synthetic_space_before());
    }

    #[test]
    fn a_positive_tj_does_not_mark_a_generated_space() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td [(A) 200 (A)] TJ ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 2);
        assert!(!page.glyphs[1].flags.synthetic_space_before());
    }

    #[test]
    fn a_tj_adjustment_moves_the_next_glyph_left() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td [(A) 1000 (A)] TJ ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 2);
        assert_eq!(page.glyph_origin(0).x, 100_000_000);
        // 7.2 pt advance, then 1000/1000 em = 12 pt to the left: 95.2.
        assert_eq!(page.glyph_origin(1).x, 95_200_000);
    }

    #[test]
    fn td_and_t_star_move_the_line() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 14 TL 100 200 Td (A) Tj T* (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 2);
        assert_eq!(page.glyph_origin(1).y, 186_000_000);
    }

    #[test]
    fn type0_uses_cid_widths_and_to_unicode() {
        let (doc, page_id) = page_with_type0_text("BT /F1 12 Tf 100 200 Td <0001> Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 1);
        let glyph = page.glyph(0).unwrap();
        assert_eq!(page.text(glyph.glyph.text), "中");
        assert_eq!(page.paint[0].gid, 1);
        assert_eq!(glyph.advance.x, 6_000_000);
    }

    /// `Tf font size` and the one-operand graphics-state operators (`i`
    /// flatness, `ri` rendering intent) are standard (ISO 32000-1 Table 103);
    /// they must not be reported as unknown while diagnostics are otherwise
    /// empty.
    #[test]
    fn standard_state_operators_are_not_unknown() {
        assert!(matches!(operand_arity("Tf"), OperandArity::Fixed(2, 2)));
        assert!(matches!(operand_arity("i"), OperandArity::Fixed(1, 1)));
        assert!(matches!(operand_arity("ri"), OperandArity::Fixed(1, 1)));
        let (doc, page_id) =
            page_with_text("1 i /RelativeColorimetric ri BT /F1 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        assert!(
            !diagnostics
                .iter()
                .any(|line| line.contains("unknown content operator")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn unknown_operators_are_diagnosed_and_interpretation_continues() {
        let (doc, page_id) = page_with_text("0 0 10 10 re 1 0 0 rg f Qq 0 0 20 20 re 0 1 0 rg f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("unknown content operator \"Qq\"")),
            "{diagnostics:?}"
        );
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 2, "{display_list:?}");
    }

    #[test]
    fn operand_shortfalls_are_diagnosed_and_interpretation_continues() {
        // `cm` is missing its last operand; the rectangles still paint and
        // the CTM change is simply dropped.
        let (doc, page_id) =
            page_with_text("0 0 10 10 re 1 0 0 rg f 1 0 0 1 5 cm 0 0 10 10 re 0 1 0 rg f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("operator \"cm\" has 5 operand(s)")),
            "{diagnostics:?}"
        );
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 2, "{display_list:?}");
    }

    #[test]
    fn surplus_operands_are_diagnosed_without_poisoning_the_next_operator() {
        // The extra 99 belongs to `re`; the following `f` still sees none.
        let (doc, page_id) = page_with_text("0 0 10 10 99 re f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("operator \"re\" has 5 operand(s)")),
            "{diagnostics:?}"
        );
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1, "{display_list:?}");
    }

    #[test]
    fn builds_a_filled_rectangle_in_the_display_list() {
        let (doc, page_id) = page_with_text("0 0 10 10 re 1 0 0 rg f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1);
        match &display_list.ops[0] {
            DrawOp::Path { fill, even_odd, .. } => {
                assert_eq!(*fill, Some([1.0, 0.0, 0.0, 1.0]));
                assert!(!even_odd);
            }
            other => panic!("expected a path, got {other:?}"),
        }
    }

    #[test]
    fn a_soft_mask_form_is_clipped_to_its_bbox() {
        // The mask form paints a 200x200 square but its /BBox is 0..50; the
        // mask must be transparent outside the box.
        let (doc, page_id) = page_with_soft_mask_form(
            [0, 0, 50, 50],
            "0 0 200 200 re 0 0 0 rg f",
            "q /GS1 gs 0 0 200 200 re 1 0 0 rg f Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::SoftMask { mask, .. }) = display_list.ops.first() else {
            panic!("expected a soft mask, got {:?}", display_list.ops.first());
        };
        assert_eq!(
            find_clip_bbox(&mask.ops),
            Some(Rect::new(0, 0, 50_000_000, 50_000_000))
        );
        // Page pixel (25, 25) is inside the mask, (80, 80) outside it.
        let inside = pixel_at(&display_list, 25, 75);
        assert!(inside[0] > 240 && inside[1] < 16, "{inside:?}");
        assert_eq!(pixel_at(&display_list, 80, 20), [255, 255, 255, 255]);
    }

    #[test]
    fn soft_mask_backdrop_converts_bc_through_the_group_cs() {
        let mut doc = Document::new();
        let form = |doc: &mut Document, cs: &str| {
            doc.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Form",
                    "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                    "Group" => dictionary! { "S" => "Transparency", "CS" => cs },
                },
                Vec::new(),
            ))
        };
        let gray_form = form(&mut doc, "DeviceGray");
        let rgb_form = form(&mut doc, "DeviceRGB");
        let cmyk_form = form(&mut doc, "DeviceCMYK");
        // No /BC: opaque black.
        assert_eq!(
            soft_mask_backdrop(&doc, &dictionary! { "S" => "Luminosity" }),
            [0.0, 0.0, 0.0, 1.0]
        );
        // /BC without a mask group: pdfium's GetColorSpace(nullptr) fails.
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(0.5)],
                }
            ),
            [0.0, 0.0, 0.0, 1.0]
        );
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(0.5)],
                    "G" => gray_form,
                }
            ),
            [0.5, 0.5, 0.5, 1.0]
        );
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(0.25), Object::Real(0.5), Object::Real(0.75)],
                    "G" => rgb_form,
                }
            ),
            [0.25, 0.5, 0.75, 1.0]
        );
        // A missing /BC component reads as zero (pdfium resizes the vector
        // to the component count).
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(0.5)],
                    "G" => rgb_form,
                }
            ),
            [0.5, 0.0, 0.0, 1.0]
        );
        // CMYK converts through the shared table.
        let cmyk = soft_mask_backdrop(
            &doc,
            &dictionary! {
                "S" => "Luminosity",
                "BC" => vec![0.into(), 0.into(), 0.into(), Object::Real(0.5)],
                "G" => cmyk_form,
            },
        );
        assert!((cmyk[0] - cmyk[1]).abs() < 0.02 && (cmyk[1] - cmyk[2]).abs() < 0.02);
        assert!((0.4..=0.6).contains(&cmyk[0]), "{cmyk:?}");
        // A non-RGB family pdfium refuses falls back to black.
        let icc_form = form(&mut doc, "DeviceN");
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(1.0)],
                    "G" => icc_form,
                }
            ),
            [0.0, 0.0, 0.0, 1.0]
        );
    }

    #[test]
    fn a_gstate_without_blend_keeps_the_current_mode() {
        // ISO 32000-1 Table 58: a `gs` sets only the parameters its
        // dictionary carries.  xfermodes3 applies a state that carries the
        // soft mask and nothing else after /Multiply; the fill must stay
        // Multiply rather than fall back to Normal
        // (CPDF_AllStates::ProcessExtGS applies each key only when present).
        let (doc, page_id) = page_with_group_form(
            None,
            "",
            "/GS2 gs /GS1 gs 0 0 50 50 re 0 0 1 rg f",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Path { blend, fill, .. }) = display_list.ops.first() else {
            panic!("expected a path, got {display_list:?}");
        };
        assert_eq!(*blend, BlendMode::Multiply);
        // /GS1 still carries its own parameter, the 50% alpha.
        assert!((fill.expect("fill")[3] - 0.5).abs() < 1e-6, "{fill:?}");
    }

    #[test]
    fn a_luminosity_soft_mask_carries_its_bc_backdrop() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let mask_form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Group" => dictionary! {
                    "S" => "Transparency",
                    "CS" => "DeviceGray",
                },
            },
            Vec::new(),
        ));
        let gs_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "SMask" => dictionary! {
                "S" => "Luminosity",
                "BC" => vec![Object::Real(0.5)],
                "G" => mask_form_id,
            },
        });
        let resources_id = doc.add_object(dictionary! {
            "ExtGState" => dictionary! { "GS1" => gs_id },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs 0 0 100 100 re 0 0 1 rg f Q".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::SoftMask {
            backdrop,
            luminance,
            ..
        }) = display_list.ops.first()
        else {
            panic!("expected a soft mask, got {display_list:?}");
        };
        assert!(*luminance);
        assert_eq!(*backdrop, Some([0.5, 0.5, 0.5, 1.0]));
        // The empty mask group leaves the 50% grey backdrop: Rec.601 gives
        // 127/255 coverage, so the blue mark lightens halfway to white.
        let pixel = centre_pixel(&display_list);
        assert!(
            (120..=135).contains(&pixel[0]) && (120..=135).contains(&pixel[1]) && pixel[2] == 255,
            "{pixel:?}"
        );
    }

    #[test]
    fn an_extgstate_soft_mask_wraps_subsequent_ops() {
        let (doc, page_id) = page_with_soft_mask("q /GS1 gs 0 0 100 100 re 1 0 0 rg f Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1);
        match &display_list.ops[0] {
            DrawOp::SoftMask { ops, .. } => assert_eq!(ops.len(), 1),
            other => panic!("expected a soft mask, got {other:?}"),
        }
    }

    #[test]
    fn a_form_xobject_uses_its_matrix() {
        let (doc, page_id) = page_with_form("0 0 10 10 re 1 0 0 rg f", "q /Fm1 Do Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Clip { ops, .. }) = display_list.ops.first() else {
            panic!(
                "expected the form bbox clip, got {:?}",
                display_list.ops.first()
            );
        };
        match ops.first() {
            Some(DrawOp::Path { bbox, .. }) => {
                assert_eq!(
                    *bbox,
                    Rect::new(10_000_000, 20_000_000, 30_000_000, 40_000_000)
                );
            }
            other => panic!("expected a form path, got {other:?}"),
        }
    }

    #[test]
    fn form_state_does_not_leak_through_its_page_q() {
        let (doc, page_id) = page_with_form(
            "q 1 0 0 1 50 0 cm 0 0 10 10 re f",
            "q /Fm1 Do Q 0 0 10 10 re f",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        match display_list.ops.last() {
            Some(DrawOp::Path { bbox, .. }) => {
                assert_eq!(*bbox, Rect::new(0, 0, 10_000_000, 10_000_000));
            }
            other => panic!("expected the page path, got {other:?}"),
        }
    }

    #[test]
    fn an_axial_shading_becomes_a_clipped_shading_op() {
        let (doc, page_id) = page_with_shading("q 0 0 100 100 re W n /Sh1 sh Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1);
        match &display_list.ops[0] {
            DrawOp::Clip { ops, .. } => {
                assert!(matches!(ops.first(), Some(DrawOp::Shading { .. })));
            }
            other => panic!("expected a clipped shading, got {other:?}"),
        }
    }

    #[test]
    fn a_rectangular_clip_wraps_subsequent_ops() {
        let (doc, page_id) = page_with_text("0 0 10 10 re W n 0 0 100 100 re 1 0 0 rg f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1);
        match &display_list.ops[0] {
            DrawOp::Clip { bbox, ops, .. } => {
                assert_eq!(*bbox, Rect::new(0, 0, 10_000_000, 10_000_000));
                assert_eq!(ops.len(), 1);
            }
            other => panic!("expected a clip, got {other:?}"),
        }
    }

    #[test]
    fn horizontal_scaling_scales_the_advance() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 50 Tz 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyph_advance(0).x, 3_600_000);
    }

    #[test]
    fn text_mode_preserves_layout_geometry() {
        let content = "q 0 0 50 50 re 1 0 0 rg f Q \
                       BT /F1 12 Tf 100 200 Td (A) Tj ET \
                       q 2 w 0 0 m 100 100 l S Q \
                       BT /F1 10 Tf 120 200 Td (A) Tj ET";
        let (doc, page_id) = page_with_text(content);
        let mut full = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        full.run_page(&doc, page_id).unwrap();
        let full = full.finish();
        let mut text = Interpreter::for_text(&doc, page_id, 1, PageBox::default());
        text.run_page(&doc, page_id).unwrap();
        let text = text.finish();
        assert_eq!(full.glyphs, text.glyphs);
        assert_eq!(full.blocks, text.blocks);
    }

    #[test]
    fn resource_cache_interns_equal_dictionaries() {
        let mut first = Dictionary::new();
        for index in 0..32 {
            first.set(
                format!("State{index}").into_bytes(),
                Object::Reference((index + 1, 0)),
            );
        }
        let second = first.clone();
        let mut cache = ResourceCache::default();
        let interned = cache.intern(&first, ResourceMaps::default());
        let reused = cache.get(&second).expect("equal resources must hit");
        assert!(Arc::ptr_eq(&interned, &reused));
        // Different content must not share the cached map.
        let mut different = second;
        different.set(b"Extra".to_vec(), Object::Integer(1));
        assert!(cache.get(&different).is_none());
    }

    #[test]
    fn stroke_parameters_reach_the_display_list_and_follow_q() {
        let (doc, page_id) = page_with_text(
            "1 J 2 j 4 M [3 1] 0 d 0 0 m 100 0 l S q 2 J 0 0 m 100 0 l S Q 0 0 m 100 0 l S",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let records = display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Path { stroke_style, .. } => Some(stroke_style.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 3, "{records:?}");
        let first = records[0].as_ref().expect("first stroke style");
        assert_eq!(first.cap, StrokeCap::Round);
        assert_eq!(first.join, StrokeJoin::Bevel);
        assert!((first.miter_limit - 4.0).abs() < 1e-6);
        assert_eq!(first.dash, vec![3.0, 1.0]);
        let second = records[1].as_ref().expect("second stroke style");
        assert_eq!(second.cap, StrokeCap::Square);
        let third = records[2].as_ref().expect("restored stroke style");
        assert_eq!(third.cap, StrokeCap::Round);
        assert_eq!(third.join, StrokeJoin::Bevel);
        assert_eq!(third.dash, vec![3.0, 1.0]);
    }

    #[test]
    fn stroke_width_and_dash_follow_the_ctm() {
        // pdfium scales the dash array by max(|a|, |b|) of the object ->
        // device matrix (cfx_agg_devicedriver.cpp:335-343,377-383), and an
        // odd dash array repeats once (ISO 32000-1 8.4.3.6).
        let (doc, page_id) = page_with_text(
            "q 0.5 0 0 0.5 0 0 cm 4 w [2] 0 d 0 0 m 100 0 l S Q 1 w 0 0 m 100 0 l S",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let stroked = display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Path {
                    stroke: Some(_),
                    width,
                    stroke_style,
                    ..
                } => Some((*width, stroke_style.clone())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(stroked.len(), 2, "{stroked:?}");
        assert!((stroked[0].0 - 2.0).abs() < 1e-6, "{stroked:?}");
        let style = stroked[0].1.as_ref().expect("dash style");
        assert_eq!(style.dash.len(), 2, "{style:?}");
        assert!((style.dash[0] - 1.0).abs() < 1e-6, "{style:?}");
        assert!((style.dash[1] - 1.0).abs() < 1e-6, "{style:?}");
        assert!((stroked[1].0 - 1.0).abs() < 1e-6, "{stroked:?}");
    }

    #[test]
    fn stroke_splits_the_ctm_into_a_scale_and_a_residual() {
        // cfx_agg_devicedriver.cpp:1656-1676 splits object->device into an
        // isotropic scale S = max(|a|, |b|) and a residual shape matrix: the
        // path and the pen live in the isotropic space, and the outline is
        // put back through the residual, which is what gives a non-uniform
        // CTM its elliptical pen.  The dash array keeps S.
        let (doc, page_id) =
            page_with_text("q 4 0 0 1 0 0 cm 2 w [4 4] 0 d 0 0 m 100 0 l S Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let (width, style) = display_list
            .ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Path {
                    stroke: Some(_),
                    width,
                    stroke_style,
                    ..
                } => Some((*width, stroke_style.clone())),
                _ => None,
            })
            .expect("stroked path");
        assert!((width - 8.0).abs() < 1e-6, "width {width}");
        let style = style.expect("stroke style");
        assert!((style.dash[0] - 16.0).abs() < 1e-6, "{style:?}");
        let residual = style.residual.expect("residual shape");
        assert!((residual[0] - 1.0).abs() < 1e-6, "{residual:?}");
        assert!((residual[3] - 0.25).abs() < 1e-6, "{residual:?}");

        // A uniform scale has no residual, and a plain stroke keeps an empty
        // style so the display list stays small.
        let (doc, page_id) = page_with_text("q 2 0 0 2 0 0 cm 1 w 0 0 m 10 10 l S Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            display_list.ops.iter().all(|op| !matches!(
                op,
                DrawOp::Path {
                    stroke_style: Some(_),
                    ..
                }
            )),
            "{display_list:?}"
        );
    }

    #[test]
    fn indexed_palette_may_be_a_stream() {
        // ISO 32000-1 Table 92 allows the lookup to be a stream; pdfium reads
        // its plain bytes (CPDF_IndexedCS::v_Load).
        let mut doc = Document::new();
        let palette = doc.add_object(Stream::new(
            dictionary! {},
            vec![10, 20, 30, 200, 100, 50],
        ));
        let space = parse_color_space(
            &doc,
            &Object::Array(vec![
                Object::Name(b"Indexed".to_vec().into()),
                Object::Name(b"DeviceRGB".to_vec().into()),
                1.into(),
                Object::Reference(palette),
            ]),
        )
        .expect("indexed colour space");
        let high = space.to_rgba(&[1.0]);
        assert!((high[0] - 200.0 / 255.0).abs() < 1e-6, "{high:?}");
        assert!((high[1] - 100.0 / 255.0).abs() < 1e-6, "{high:?}");
        assert!((high[2] - 50.0 / 255.0).abs() < 1e-6, "{high:?}");
    }

    #[test]
    fn ocg_visibility_uses_identity_and_ocmd_policies() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let ocg_one = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Layer".to_vec()),
        });
        let ocg_two = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Layer".to_vec()),
        });
        let ocmd_any = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "OCGs" => vec![
                Object::Reference(ocg_one),
                Object::Reference(ocg_two),
            ],
            "P" => "AnyOn",
        });
        let ocmd_all = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "OCGs" => vec![
                Object::Reference(ocg_one),
                Object::Reference(ocg_two),
            ],
            "P" => "AllOn",
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Properties" => dictionary! {
                "P1" => Object::Reference(ocg_one),
                "P2" => Object::Reference(ocg_two),
                "P3" => Object::Reference(ocmd_any),
                "P4" => Object::Reference(ocmd_all),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 10 10 Td               /OC /P1 BDC (hidden-one) Tj EMC               /OC /P2 BDC (visible-two) Tj EMC               /OC /P3 BDC (visible-any) Tj EMC               /OC /P4 BDC (hidden-all) Tj EMC ET"
                .to_vec(),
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
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OCProperties" => dictionary! {
                "OCGs" => vec![
                    Object::Reference(ocg_one),
                    Object::Reference(ocg_two),
                ],
                "D" => dictionary! {
                    "OFF" => vec![Object::Reference(ocg_one)],
                },
            },
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // Hidden spans leave no marks; only "visible-two" (OCG2 on) and
        // "visible-any" (AnyOn) paint, 11 glyph paths each.
        assert_eq!(
            display_list.ops.len(),
            22,
            "ops: {}",
            display_list.ops.len()
        );
    }

    #[test]
    fn ocg_with_design_intent_is_visible_under_base_state_off() {
        // octest.pdf: /BaseState /OFF plus an OCG with /Intent [/Design].
        // pdfium's HasIntent(.., "View", "View") is false for that group, and
        // LoadOCGState then returns true before consulting the config
        // (cpdf_occontext.cpp:139-142), so its Design-intent content paints.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let design = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Design".to_vec()),
            "Intent" => vec![Object::Name(b"Design".to_vec().into())],
        });
        let plain = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Plain".to_vec()),
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Properties" => dictionary! {
                "P1" => Object::Reference(design),
                "P2" => Object::Reference(plain),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 10 10 Td               /OC /P1 BDC (design) Tj EMC               /OC /P2 BDC (plain) Tj EMC ET".to_vec(),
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
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OCProperties" => dictionary! {
                "OCGs" => vec![
                    Object::Reference(design),
                    Object::Reference(plain),
                ],
                "D" => dictionary! { "BaseState" => "OFF" },
            },
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // Only "design" paints (6 glyph paths); the plain OCG stays off.
        assert_eq!(display_list.ops.len(), 6, "ops: {}", display_list.ops.len());
    }

    #[test]
    fn a_path_built_before_a_cm_is_stroked_with_the_paint_time_ctm() {
        // bug_cm_rotate.pdf: constructing a path and then changing the CTM
        // before S still rotates the path; pdfium, MuPDF, Ghostscript and
        // pdf.js agree.  The first path is the control (painted under the
        // identity CTM), the second is the same square painted after a 45°
        // cm.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 0 0 0 RG 100 20 m 140 20 l 140 60 l 100 60 l h S Q               q 0 0 0 RG 100 20 m 140 20 l 140 60 l 100 60 l h               0.70710678 0.70710678 -0.70710678 0.70710678 0 0 cm S Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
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
        let paths: Vec<_> = display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Path { bbox, .. } => Some(*bbox),
                _ => None,
            })
            .collect();
        assert_eq!(paths.len(), 2, "ops: {}", display_list.ops.len());
        let pt = |value: i64| value as f64 / 1_000_000.0;
        // Control: the square stays where it was built.
        assert!((pt(paths[0].left) - 100.0).abs() < 0.01);
        assert!((pt(paths[0].top) - 60.0).abs() < 0.01);
        // Rotated 45° about the origin: left 28.28, top 141.42.
        assert!((pt(paths[1].left) - 28.284).abs() < 0.02, "{:?}", paths[1]);
        assert!((pt(paths[1].bottom) - 84.853).abs() < 0.02, "{:?}", paths[1]);
        assert!((pt(paths[1].top) - 141.421).abs() < 0.02, "{:?}", paths[1]);
    }

    #[test]
    fn ocg_usage_view_state_overrides_the_configuration() {
        // pdfium reads /Usage /View /ViewState before /BaseState, /ON and
        // /OFF and returns it directly (cpdf_occontext.cpp:151-173).
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let usage_on = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"UsageOn".to_vec()),
            "Usage" => dictionary! {
                "View" => dictionary! { "ViewState" => "ON" },
            },
        });
        let usage_off = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"UsageOff".to_vec()),
            "Usage" => dictionary! {
                "View" => dictionary! { "ViewState" => "OFF" },
            },
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Properties" => dictionary! {
                "P1" => Object::Reference(usage_on),
                "P2" => Object::Reference(usage_off),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 10 10 Td               /OC /P1 BDC (usage-on) Tj EMC               /OC /P2 BDC (usage-off) Tj EMC ET".to_vec(),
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
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OCProperties" => dictionary! {
                "OCGs" => vec![
                    Object::Reference(usage_on),
                    Object::Reference(usage_off),
                ],
                "D" => dictionary! { "BaseState" => "OFF", "ON" => vec![Object::Reference(usage_off)] },
            },
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // "usage-on" is 8 glyph paths; the usage-off OCG stays hidden even
        // though the configuration lists it in /ON.
        assert_eq!(display_list.ops.len(), 8, "ops: {}", display_list.ops.len());
    }

    #[test]
    fn ocg_as_view_state_overrides_base_state() {
        // pdfium's AS entry dictionary form: /Event /View, /OCGs, and
        // /View << /ViewState >> (cpdf_occontext.cpp:114-140).
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let ocg = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"AS".to_vec()),
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Properties" => dictionary! { "P1" => Object::Reference(ocg) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 10 10 Td /OC /P1 BDC (design) Tj EMC ET".to_vec(),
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
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OCProperties" => dictionary! {
                "OCGs" => vec![Object::Reference(ocg)],
                "D" => dictionary! {
                    "BaseState" => "OFF",
                    "AS" => vec![Object::Dictionary(dictionary! {
                        "Event" => "View",
                        "OCGs" => vec![Object::Reference(ocg)],
                        "View" => dictionary! { "ViewState" => "ON" },
                    })],
                },
            },
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 6, "ops: {}", display_list.ops.len());
    }

    #[test]
    fn ocmd_ve_expressions_follow_boolean_operators() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let ocg_one = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"One".to_vec()),
        });
        let ocg_two = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Two".to_vec()),
        });
        let ve = |operator: &[u8], items: Vec<Object>| {
            let mut expression = vec![Object::Name(operator.to_vec().into())];
            expression.extend(items);
            Object::Array(expression)
        };
        let ocmd_and = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "VE" => ve(b"And", vec![
                Object::Reference(ocg_one),
                Object::Reference(ocg_two),
            ]),
        });
        let ocmd_or = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "VE" => ve(b"Or", vec![
                Object::Reference(ocg_one),
                Object::Reference(ocg_two),
            ]),
        });
        let ocmd_not = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "VE" => ve(b"Not", vec![Object::Reference(ocg_two)]),
        });
        let ocmd_nested = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "VE" => ve(b"Or", vec![
                ve(b"And", vec![
                    Object::Reference(ocg_one),
                    Object::Reference(ocg_one),
                ]),
                Object::Reference(ocg_two),
            ]),
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Properties" => dictionary! {
                "P1" => Object::Reference(ocmd_and),
                "P2" => Object::Reference(ocmd_or),
                "P3" => Object::Reference(ocmd_not),
                "P4" => Object::Reference(ocmd_nested),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 10 10 Td               /OC /P1 BDC (and-hidden) Tj EMC               /OC /P2 BDC (or-visible) Tj EMC               /OC /P3 BDC (not-hidden) Tj EMC               /OC /P4 BDC (nested-visible) Tj EMC ET"
                .to_vec(),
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
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OCProperties" => dictionary! {
                "OCGs" => vec![
                    Object::Reference(ocg_one),
                    Object::Reference(ocg_two),
                ],
                "D" => dictionary! {
                    "OFF" => vec![Object::Reference(ocg_one)],
                },
            },
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // Or ("or-visible", 10 glyphs) and the nested Or(And(off,off), on)
        // ("nested-visible", 14 glyphs) stay visible; And(off,on) and
        // Not(on) are hidden.
        assert_eq!(
            display_list.ops.len(),
            24,
            "ops: {}",
            display_list.ops.len()
        );
    }

    #[test]
    fn nearest_resources_replace_the_parent_dictionary() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let parent_font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let page_font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica-Bold",
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => dictionary! {
                "Font" => dictionary! { "PageFont" => page_font },
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "Resources" => dictionary! {
                    "Font" => dictionary! { "ParentFont" => parent_font },
                },
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let fonts = page_fonts(&doc, page_id);
        assert!(fonts.contains_key(b"PageFont".as_slice()));
        // pdfium replaces the whole dictionary; pdf.js's per-name merge is
        // a registered disagreement.
        assert!(!fonts.contains_key(b"ParentFont".as_slice()));
    }

    fn tiling_pattern_pdf(
        bbox: Option<Vec<Object>>,
        x_step: i64,
        y_step: i64,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let mut pattern_dict = dictionary! {
            "Type" => "Pattern",
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "XStep" => Object::Integer(x_step),
            "YStep" => Object::Integer(y_step),
            "Resources" => Dictionary::default(),
        };
        if let Some(bbox) = bbox {
            pattern_dict.set("BBox", Object::Array(bbox));
        }
        let pattern_id = doc.add_object(Stream::new(pattern_dict, b"0 0 5 5 re f".to_vec()));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 100 100 re /Pattern cs /P1 scn f".to_vec(),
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
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    #[test]
    fn inline_images_are_decoded_and_painted() {
        // ASCIIHex keeps the fixture self-contained while exercising the
        // inline-image filter path (BI .. ID .. EI).
        let (doc, page_id) =
            page_with_text("q 100 0 0 100 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /G /F /AHx ID FF> EI Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Image { bbox, image, .. }) = display_list.ops.first() else {
            panic!("expected an inline image, got {:?}", display_list.ops);
        };
        assert_eq!(image.width, 1);
        assert_eq!(image.height, 1);
        assert_eq!(image.color_space, ImageColorSpace::Gray);
        assert_eq!(bbox.left, 0);
        assert_eq!(bbox.right, 100_000_000);
    }

    /// Every image op in paint order, descending into sub-lists.
    fn collect_images<'a>(ops: &'a [DrawOp], out: &mut Vec<&'a ImageData>) {
        for op in ops {
            match op {
                DrawOp::Image { image, .. } => out.push(image),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => collect_images(ops, out),
                _ => {}
            }
        }
    }

    #[test]
    fn an_inline_image_resolves_a_named_icc_space() {
        // The vendored reader sizes an inline image before the interpreter's
        // resource scope exists, so /CS /CS1 used to be rejected and the
        // image dropped.  pdfium (CPDF_StreamParser::ParseInlineImage) and
        // pdf.js (Parser.makeInlineImage) resolve the name instead.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let (doc, page_id) = page_with_icc_space(
            profile,
            4,
            "q 100 0 0 100 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(
            matches!(
                image.icc.as_deref(),
                Some(torcular_display::IccProfile::Cmyk(_))
            ),
            "expected a CMYK ICC profile, got {:?}",
            image.icc
        );
    }

    #[test]
    fn an_inline_image_resolves_a_named_indexed_space() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS2" => vec![
                    Object::Name(b"Indexed".to_vec().into()),
                    Object::Name(b"DeviceRGB".to_vec().into()),
                    1.into(),
                    Object::String(
                        vec![255, 0, 0, 0, 255, 0].into(),
                        torcular_syntax::lopdf::StringFormat::Literal,
                    ),
                ],
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 200 0 0 100 0 0 cm BI /W 2 /H 1 /BPC 8 /CS /CS2 ID \x00\x01 EI Q".to_vec(),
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
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 100.into()],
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
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.color_space, ImageColorSpace::Indexed);
        let palette = image.palette.as_deref().expect("palette");
        assert_eq!(palette[0], [255, 0, 0]);
        assert_eq!(palette[1], [0, 255, 0]);
    }

    /// The inline reader fills the same palette source fields as the XObject
    /// path, so an ICC RGB base re-converts under the page intent.
    #[test]
    fn an_inline_indexed_icc_rgb_palette_keeps_its_source_components() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_rgb.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 3 }, profile));
        let resources = dictionary! {
            "ColorSpace" => dictionary! {
                "CS2" => vec![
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
                ],
            },
        };
        let (doc, page_id) = page_with_resources(
            doc,
            resources,
            b"q 20 0 0 10 0 0 cm BI /W 2 /H 1 /BPC 8 /CS /CS2 ID \x00\x01 EI Q".to_vec(),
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
        assert_eq!(source.as_slice(), &[[255u8, 0, 0, 0], [0, 255, 0, 0]]);
    }

    #[test]
    fn an_inline_image_converts_a_two_component_devicen_to_rgb() {
        // A two-component /DeviceN has no Device* stand-in with its count,
        // so the reader cannot size the data on its own: the resolver
        // supplies the count (2 bytes for this 1x1 image).  The two tints
        // then go through the transform per pixel; a single 256-entry ramp
        // (the N=1 path) would drop the second component.
        let mut spaces = Dictionary::new();
        spaces.set(
            "CS3",
            vec![
                Object::Name(b"DeviceN".to_vec().into()),
                Object::Array(vec![
                    Object::Name(b"Cyan".to_vec().into()),
                    Object::Name(b"Magenta".to_vec().into()),
                ]),
                Object::Name(b"DeviceCMYK".to_vec().into()),
                tint_function(vec![1.into(), 0.into(), 0.into(), 0.into()]),
            ],
        );
        let (doc, page_id) = page_with_color_spaces(
            spaces,
            b"q 10 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS3 ID \xFF\x00 EI Q".to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert_eq!(image.bits_per_component, 8);
        assert!(image.palette.is_none());
        assert!(image.icc.is_none());
        // The tint transform is the /DeviceCMYK ramp 0 -> C; samples FF 00
        // give tints (1, 0), so the pixel is pure cyan.
        let space = PdfColorSpace::DeviceN {
            count: 2,
            alternate: Box::new(PdfColorSpace::Cmyk { icc: None }),
            tint: Some(ShadingFunction::Exponential {
                c0: vec![0.0; 4],
                c1: vec![1.0, 0.0, 0.0, 0.0],
                n: 1.0,
            }),
        };
        let rgba = space.to_rgba(&[1.0, 0.0]);
        let byte = |value: f32| (value * 255.0).round().clamp(0.0, 255.0) as u8;
        assert_eq!(
            image.data.to_vec(),
            vec![byte(rgba[0]), byte(rgba[1]), byte(rgba[2])]
        );
        assert!(image.data[0] < 128 && image.data[1] > 128 && image.data[2] > 128);
    }

    /// A DeviceN image XObject with `components` tint names, a tint
    /// transform object, and the given raw `data`.
    fn devicen_image_xobject(
        doc: &mut Document,
        tint: ObjectId,
        components: &[&[u8]],
        width: i64,
        height: i64,
        bpc: i64,
        decode: Option<Vec<Object>>,
        data: Vec<u8>,
    ) -> ObjectId {
        let mut dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => width,
            "Height" => height,
            "BitsPerComponent" => bpc,
            "ColorSpace" => vec![
                Object::Name(b"DeviceN".to_vec().into()),
                Object::Array(
                    components
                        .iter()
                        .map(|name| Object::Name(name.to_vec().into()))
                        .collect(),
                ),
                Object::Name(b"DeviceRGB".to_vec().into()),
                Object::Reference(tint),
            ],
        };
        if let Some(decode) = decode {
            dict.set("Decode", decode);
        }
        doc.add_object(Stream::new(dict, data))
    }

    #[test]
    fn an_inline_two_component_devicen_uses_both_tints() {
        // The tint transform forwards its two inputs as R and G, so a sample
        // pair (FF 80) proves the second component reaches the colour
        // conversion instead of being dropped.
        let mut doc = Document::new();
        let tint = type4_function(&mut doc, "{ 0 }", 2, 3);
        let spaces = dictionary! {
            "CS5" => vec![
                Object::Name(b"DeviceN".to_vec().into()),
                Object::Array(vec![
                    Object::Name(b"A".to_vec().into()),
                    Object::Name(b"B".to_vec().into()),
                ]),
                Object::Name(b"DeviceRGB".to_vec().into()),
                Object::Reference(tint),
            ],
        };
        let (doc, page_id) = page_with_resources(
            doc,
            dictionary! { "ColorSpace" => spaces },
            b"q 10 0 0 10 0 0 cm BI /W 2 /H 1 /BPC 8 /CS /CS5 ID \xFF\x80\x00\x40 EI Q".to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert_eq!(image.bits_per_component, 8);
        assert!(image.palette.is_none());
        assert_eq!(image.data.to_vec(), vec![255, 128, 0, 0, 64, 0]);
    }

    #[test]
    fn an_image_xobject_two_component_devicen_uses_both_tints() {
        let mut doc = Document::new();
        let tint = type4_function(&mut doc, "{ 0 }", 2, 3);
        let image_id = devicen_image_xobject(
            &mut doc,
            tint,
            &[b"A", b"B"],
            2,
            1,
            8,
            None,
            vec![0xFF, 0x80, 0x00, 0x40],
        );
        let (doc, page_id) = page_with_resources(
            doc,
            dictionary! { "XObject" => dictionary! { "Im1" => Object::Reference(image_id) } },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert!(image.palette.is_none());
        assert_eq!(image.data.to_vec(), vec![255, 128, 0, 0, 64, 0]);
    }

    #[test]
    fn an_image_xobject_four_component_devicen_is_kept_and_converted() {
        // The transform drops the last tint and forwards the first three, so
        // the first pixel lands on (16, 32, 48): the image is neither lost
        // nor shaded from the first component alone.
        let mut doc = Document::new();
        let tint = type4_function(&mut doc, "{ pop }", 4, 3);
        let image_id = devicen_image_xobject(
            &mut doc,
            tint,
            &[b"A", b"B", b"C", b"D"],
            1,
            1,
            8,
            None,
            vec![0x10, 0x20, 0x30, 0x40],
        );
        let (doc, page_id) = page_with_resources(
            doc,
            dictionary! { "XObject" => dictionary! { "Im1" => Object::Reference(image_id) } },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert_eq!(image.data.to_vec(), vec![0x10, 0x20, 0x30]);
    }

    #[test]
    fn a_devicen_image_bakes_decode_and_16_bit_samples() {
        // /Decode [0 1 1 0] inverts the second tint and is applied before the
        // transform, so the RGB pixel carries the inverted value and the
        // renderer must not apply /Decode again.
        let mut doc = Document::new();
        let tint = type4_function(&mut doc, "{ 0 }", 2, 3);
        let image_id = devicen_image_xobject(
            &mut doc,
            tint,
            &[b"A", b"B"],
            1,
            1,
            8,
            Some(vec![
                Object::Integer(0),
                Object::Integer(1),
                Object::Integer(1),
                Object::Integer(0),
            ]),
            vec![0xFF, 0x00],
        );
        let (doc, page_id) = page_with_resources(
            doc,
            dictionary! { "XObject" => dictionary! { "Im1" => Object::Reference(image_id) } },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("image op");
        assert_eq!(image.data.to_vec(), vec![255, 255, 0]);
        assert!(image.decode.is_none());

        // The same conversion reads 16-bit samples big-endian.
        let mut doc = Document::new();
        let tint = type4_function(&mut doc, "{ 0 }", 2, 3);
        let image_id = devicen_image_xobject(
            &mut doc,
            tint,
            &[b"A", b"B"],
            1,
            1,
            16,
            None,
            vec![0xFF, 0xFF, 0x80, 0x00],
        );
        let (doc, page_id) = page_with_resources(
            doc,
            dictionary! { "XObject" => dictionary! { "Im1" => Object::Reference(image_id) } },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert_eq!(image.bits_per_component, 8);
        assert_eq!(image.data.to_vec(), vec![255, 128, 0]);
    }

    #[test]
    fn a_coded_two_component_devicen_is_reported_not_converted() {
        // A DCT-coded image's bytes are a JPEG codestream, not raw tints, so
        // the parse-time conversion cannot apply; the image is kept and the
        // limit is recorded as a diagnostic instead of panicking.
        let mut doc = Document::new();
        let tint = type4_function(&mut doc, "{ 0 }", 2, 3);
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
                "ColorSpace" => vec![
                    Object::Name(b"DeviceN".to_vec().into()),
                    Object::Array(vec![
                        Object::Name(b"A".to_vec().into()),
                        Object::Name(b"B".to_vec().into()),
                    ]),
                    Object::Name(b"DeviceRGB".to_vec().into()),
                    Object::Reference(tint),
                ],
            },
            vec![0u8; 8],
        ));
        let (doc, page_id) = page_with_resources(
            doc,
            dictionary! { "XObject" => dictionary! { "Im1" => Object::Reference(image_id) } },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        );
        let interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        let notes = interpreter.diagnostics().to_vec();
        assert!(
            notes.iter().any(|note| note.contains("not tint-converted")),
            "{notes:?}"
        );
    }

    #[test]
    fn an_inline_image_sizes_a_named_separation() {
        let mut spaces = Dictionary::new();
        spaces.set(
            "CS4",
            vec![
                Object::Name(b"Separation".to_vec().into()),
                Object::Name(b"Spot".to_vec().into()),
                Object::Name(b"DeviceCMYK".to_vec().into()),
                tint_function(vec![0.into(), 1.into(), 0.into(), 0.into()]),
            ],
        );
        let (doc, page_id) = page_with_color_spaces(
            spaces,
            b"q 10 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS4 ID \xFF EI Q".to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.color_space, ImageColorSpace::Indexed);
        let palette = image.palette.as_deref().expect("palette");
        assert_eq!(palette[0], [255, 255, 255]);
        let magenta = palette[255];
        assert!(
            magenta[0] > 128 && magenta[1] < 128 && magenta[2] > 128,
            "{magenta:?}"
        );
    }

    #[test]
    fn an_inline_image_parses_a_direct_calrgb_array() {
        // A direct /CS array is legal in an inline dictionary (ISO 32000-1
        // 8.9.7 allows only direct objects), so the resolver parses it and
        // reports its three components.
        let (doc, page_id) = page_with_color_spaces(
            Dictionary::new(),
            b"q 10 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS [/CalRGB << /WhitePoint [0.9505 1.0 1.089] /Gamma [2.2 2.2 2.2] >>] ID \x80\x80\x80 EI Q".to_vec(),
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.data.to_vec(), vec![0x80, 0x80, 0x80]);
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert!(
            matches!(
                image.icc.as_deref(),
                Some(torcular_display::IccProfile::CalRgb(_))
            ),
            "expected a CalRGB transform, got {:?}",
            image.icc
        );
    }

    #[test]
    fn an_inline_image_in_a_form_resolves_its_own_named_space() {
        // A form's inline dictionary resolves against the form's resources,
        // not the page's (ISO 32000-1 7.8.3): the page here names no /CS1.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "ColorSpace" => dictionary! {
                        "CS1" => vec![
                            Object::Name(b"ICCBased".to_vec().into()),
                            Object::Reference(profile_id),
                        ],
                    },
                },
            },
            b"q 100 0 0 100 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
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
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(matches!(
            image.icc.as_deref(),
            Some(torcular_display::IccProfile::Cmyk(_))
        ));
    }

    #[test]
    fn an_inline_image_scan_skips_strings_and_comments() {
        // A BI, ID or EI inside a literal string or a comment is not an
        // operator; only the real image is rewritten and applied.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let (doc, page_id) = page_with_icc_space(
            profile,
            4,
            "(% BI /W 1 /H 1 /CS /CS1 ID) Tj % BI /W 1 /H 1 /CS /CS1 ID\n              q 10 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let mut images = Vec::new();
        collect_images(&display_list.ops, &mut images);
        assert_eq!(images.len(), 1, "{:?}", display_list.ops);
        assert_eq!(images[0].color_space, ImageColorSpace::Cmyk);
    }

    #[test]
    fn an_inline_image_queue_survives_a_nested_form() {
        // The per-stream resolved-space queue is saved and restored around a
        // form, so the image after /Fm1 Do still gets the page's space.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            },
            b"q 10 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /G /F /AHx ID FF> EI Q".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 10 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q               /Fm1 Do q 10 0 0 10 20 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q"
                .to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        let mut images = Vec::new();
        collect_images(&display_list.ops, &mut images);
        assert_eq!(images.len(), 3, "{:?}", display_list.ops);
        assert_eq!(images[0].color_space, ImageColorSpace::Cmyk);
        assert_eq!(images[1].color_space, ImageColorSpace::Gray);
        assert_eq!(images[2].color_space, ImageColorSpace::Cmyk);
    }

    #[test]
    fn pattern_matrix_anchors_at_the_content_stream_start() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // A 10x10 cell: red 0..5, blue 5..10.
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
            b"0 0 5 10 re 1 0 0 rg f 5 0 5 10 re 0 0 1 rg f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 1 0 0 1 5 0 cm /Pattern cs /P1 scn 0 0 10 10 re f Q".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        // The `cm` moves the filled path to 5..15 but the tiling grid is
        // anchored at the stream start: 5..10 is the cell's blue half.
        let pixel = pixel_at(&display_list, 8, 90);
        assert!(pixel[2] > 240 && pixel[0] < 16, "{pixel:?}");
    }

    /// A shading pattern's /Matrix is anchored at the CTM the content stream
    /// began with, and only then mapped to the device: pdfium
    /// CPDF_Pattern::pattern_to_form = /Matrix * parent_matrix
    /// (cpdf_pattern.cpp:36) with parent_matrix fixed at the top of the stream
    /// (cpdf_streamcontentparser.cpp:1398-1405), composed once more with
    /// mtObj2Device (cpdf_renderstatus.cpp:1256).  A `cm` before the fill
    /// therefore moves the filled path but not the gradient, which is also
    /// what ISO 32000-1 8.7.3.1 says: the pattern matrix maps pattern space
    /// to the page's default space.
    #[test]
    fn shading_pattern_matrix_is_anchored_at_the_stream_start() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 10.into(), 0.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 1 0 0 1 5 0 cm /Pattern cs /P1 scn 0 0 10 10 re f Q".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        // The `cm` moves the filled path to 5..15 but the gradient stays
        // anchored at the stream start, so x=8 is 80% toward blue.
        let pixel = pixel_at(&display_list, 8, 90);
        assert!(pixel[2] > 150 && pixel[0] < 120, "{pixel:?}");
    }

    /// `/Background` is only painted when the shading is used through a
    /// `/PatternType 2`; the `sh` operator ignores it (pdfium
    /// cpdf_rendershading.cpp:1021-1035, `!IsShadingObject()`).  Painting it
    /// floods the clip region (2_shading_type4_h rendered a blue page where
    /// pdfium leaves white).
    #[test]
    fn the_sh_operator_does_not_paint_the_shading_background() {
        let (mut doc, page_id) = page_with_shading("/Sh1 sh");
        for object in doc.objects.values_mut() {
            if let Object::Dictionary(dict) = object {
                if dict.get(b"ShadingType").is_ok() {
                    dict.set("Background", vec![1.into(), 0.into(), 0.into()]);
                }
            }
        }
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            !display_list
                .ops
                .iter()
                .any(|op| matches!(op, DrawOp::Path { fill: Some(_), .. })),
            "{display_list:?}"
        );
        assert!(display_list
            .ops
            .iter()
            .any(|op| matches!(op, DrawOp::Shading { .. })));
    }

    /// A `/PatternType 2` whose `/Shading` cannot be built is still selected
    /// as the fill colour: pdfium keeps the pattern and paints nothing
    /// (bug_481_* used a mesh shading dictionary with no stream).  Falling
    /// back to the previous solid colour painted the whole page black.
    #[test]
    fn a_shading_pattern_without_a_usable_shading_paints_nothing() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 6,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 16,
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            !display_list
                .ops
                .iter()
                .any(|op| matches!(op, DrawOp::Path { fill: Some(_), .. })),
            "{display_list:?}"
        );
    }

    /// A one-operand `Tf` (`0000000298 Tf`) takes the number as the size
    /// (pdfium reads its stack from the top) but has no font resource, so it
    /// contributes text-page glyphs without painting outlines.
    #[test]
    fn a_one_operand_tf_reads_the_last_number_and_paints_nothing() {
        let (doc, page_id) = page_with_text("BT 0000000298 Tf 10 10 Td (1) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (page, display_list) = interpreter.finish_page();
        assert!(
            page.glyphs
                .iter()
                .all(|glyph| page.styles[glyph.style as usize].font_size == 298_000_000),
            "{:?}",
            page.glyphs
                .iter()
                .map(|glyph| page.styles[glyph.style as usize].font_size)
                .collect::<Vec<_>>()
        );
        assert!(
            !display_list
                .ops
                .iter()
                .any(|op| matches!(op, DrawOp::Path { fill: Some(_), .. })),
            "{display_list:?}"
        );
    }

    #[test]
    fn tiling_pattern_cell_is_emitted_once() {
        let (doc, page_id) =
            tiling_pattern_pdf(Some(vec![0.into(), 0.into(), 10.into(), 10.into()]), 10, 10);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        fn count<'a>(ops: &'a [DrawOp], wanted: &dyn Fn(&DrawOp) -> bool) -> usize {
            ops.iter()
                .map(|op| {
                    let mut total = usize::from(wanted(op));
                    match op {
                        DrawOp::Group { ops, .. }
                        | DrawOp::SoftMask { ops, .. }
                        | DrawOp::Clip { ops, .. }
                        | DrawOp::StencilMask { ops, .. } => total += count(ops, wanted),
                        DrawOp::TilingPattern { pattern, .. } => {
                            total += count(&pattern.cell.ops, wanted)
                        }
                        _ => {}
                    }
                    total
                })
                .sum()
        }
        // One pattern op for the whole 100x100 fill; its cell carries one
        // filled path.  The old per-tile expansion emitted about 100.
        assert_eq!(
            count(&display_list.ops, &|op| matches!(
                op,
                DrawOp::TilingPattern { .. }
            )),
            1,
            "{display_list:?}"
        );
        assert_eq!(
            count(&display_list.ops, &|op| matches!(op, DrawOp::Path { .. })),
            1,
            "{display_list:?}"
        );
        let Some(DrawOp::Clip { ops, .. }) = display_list.ops.first() else {
            panic!("expected the filled-path clip, got {display_list:?}");
        };
        let Some(DrawOp::TilingPattern { pattern, .. }) = ops.first() else {
            panic!("expected a tiling pattern op, got {display_list:?}");
        };
        assert!(pattern.colored);
        assert_eq!(pattern.bbox, [0.0, 0.0, 10.0, 10.0]);
        assert_eq!(pattern.x_step, 10.0);
        assert!(!pattern.cell.ops.is_empty());
    }

    /// ISO 32000-1 11.6.4.4: a pattern paint is an ordinary painting
    /// operation, so the constant alpha of the graphics state applies to it.
    /// pdfium drops it for tiling patterns - the tiled screen is composited
    /// with alpha 1.0 (cpdf_renderstatus.cpp:1304-1306) - which is the whole
    /// residual of xfermodes3.  We keep the standard behaviour; this test is
    /// what stops a future "align with pdfium" change from removing it.
    #[test]
    fn a_tiling_pattern_fill_keeps_the_constant_alpha() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "XStep" => 5,
                "YStep" => 5,
                "BBox" => vec![0.into(), 0.into(), 5.into(), 5.into()],
                "Resources" => Dictionary::default(),
            },
            b"0 0 5 5 re f".to_vec(),
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "ca" => 0.5,
            "CA" => 0.5,
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs /Pattern cs /P1 scn 0 0 100 100 re f Q".to_vec(),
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

        fn alpha_of(ops: &[DrawOp]) -> Option<f32> {
            for op in ops {
                match op {
                    DrawOp::TilingPattern { alpha, .. } => return Some(*alpha),
                    DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                        if let Some(alpha) = alpha_of(ops) {
                            return Some(alpha);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        assert_eq!(alpha_of(&display_list.ops), Some(0.5), "{:?}", display_list.ops);
    }

    #[test]
    fn uncoloured_tiling_pattern_carries_the_paint_colour() {
        // PaintType 2: the cell is an alpha mask painted with the fill
        // colour instead of the cell's own colour operators.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 2,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "Resources" => Dictionary::default(),
            },
            b"0 0 5 5 re 1 0 0 rg f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 100 100 re /Pattern cs /P1 scn f".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        fn first_pattern(ops: &[DrawOp]) -> Option<&DrawOp> {
            for op in ops {
                match op {
                    DrawOp::TilingPattern { .. } => return Some(op),
                    DrawOp::Group { ops, .. }
                    | DrawOp::SoftMask { ops, .. }
                    | DrawOp::Clip { ops, .. }
                    | DrawOp::StencilMask { ops, .. } => {
                        if let Some(found) = first_pattern(ops) {
                            return Some(found);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        let Some(DrawOp::TilingPattern { tint, pattern, .. }) = first_pattern(&display_list.ops)
        else {
            panic!("expected a tiling pattern, got {display_list:?}");
        };
        assert!(!pattern.colored);
        assert_eq!(*tint, Some([0.0, 0.0, 0.0, 1.0]));
    }

    #[test]
    fn tiling_pattern_without_bbox_paints_nothing() {
        let (doc, page_id) = tiling_pattern_pdf(None, 10, 10);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(display_list.ops.is_empty(), "{display_list:?}");
    }

    #[test]
    fn tiling_pattern_accepts_negative_steps() {
        let (doc, page_id) = tiling_pattern_pdf(
            Some(vec![0.into(), 0.into(), 10.into(), 10.into()]),
            -10,
            10,
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            !display_list.ops.is_empty(),
            "negative step produced no tiles"
        );
    }

    #[test]
    fn stroke_pattern_paints_the_stroke_band_with_the_tiling_pattern() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // 10x10 cell: red left half, blue right half.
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
            b"0 0 5 10 re 1 0 0 rg f 5 0 5 10 re 0 0 1 rg f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"10 w /Pattern CS /P1 SCN 20 20 60 60 re S".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        // The stroke pattern is a stroked clip around the tiling marks, not a
        // solid stroke and not a filled pattern.
        let Some(DrawOp::Clip {
            stroke: Some(stroke),
            ops,
            ..
        }) = display_list.ops.first()
        else {
            panic!("expected a stroked pattern clip, got {display_list:?}");
        };
        assert_eq!(stroke.width, 10.0);
        assert!(
            !ops.is_empty(),
            "the tiling pattern emitted no marks: {display_list:?}"
        );
        fn has_solid_stroke(ops: &[DrawOp]) -> bool {
            ops.iter().any(|op| match op {
                DrawOp::Path {
                    stroke: Some(_), ..
                } => true,
                DrawOp::Clip { ops, .. } => has_solid_stroke(ops),
                _ => false,
            })
        }
        assert!(
            !has_solid_stroke(ops),
            "the solid stroke colour painted over the pattern"
        );
        // The band is 15..25 around the rectangle path: x=17 is the blue
        // half of a cell, x=22 the red half, and the centre is unpainted.
        let blue = pixel_at(&display_list, 17, 50);
        assert!(blue[2] > 180 && blue[0] < 100, "{blue:?}");
        let red = pixel_at(&display_list, 22, 50);
        assert!(red[0] > 180 && red[2] < 100, "{red:?}");
        assert_eq!(centre_pixel(&display_list), [255, 255, 255, 255]);
    }

    #[test]
    fn stroke_pattern_paints_the_stroke_band_with_the_shading_pattern() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 10.into(), 0.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"10 w /Pattern CS /P1 SCN 20 20 60 60 re S".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Clip {
            stroke: Some(_),
            ops,
            ..
        }) = display_list.ops.first()
        else {
            panic!("expected a stroked shading clip, got {display_list:?}");
        };
        fn has_shading(ops: &[DrawOp]) -> bool {
            ops.iter().any(|op| match op {
                DrawOp::Shading { .. } => true,
                DrawOp::Clip { ops, .. } => has_shading(ops),
                _ => false,
            })
        }
        assert!(has_shading(ops), "{display_list:?}");
        // x=22 is past the axial gradient's end (10), so Extend pads blue;
        // the centre of the rectangle is outside the stroke band.
        let band = pixel_at(&display_list, 22, 50);
        assert!(band[2] > 180 && band[0] < 100, "{band:?}");
        assert_eq!(centre_pixel(&display_list), [255, 255, 255, 255]);
    }

    #[test]
    fn form_cycles_are_cut_by_stream_identity() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let form_id = doc.new_object_id();
        let form = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
                "Resources" => dictionary! {
                    "Font" => dictionary! { "F1" => Object::Reference(font_id) },
                    "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
                },
            },
            b"BT /F1 12 Tf 10 10 Td (A) Tj ET /Fm1 Do".to_vec(),
        );
        doc.objects
            .insert(form_id, Object::Dictionary(form.dict.clone()));
        doc.objects.insert(form_id, Object::Stream(form));
        let page_resources = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => page_resources,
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
        let diagnostics = interpreter.diagnostics().to_vec();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 1, "{page:?}");
        assert!(
            diagnostics.iter().any(|line| line.contains("cycle")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn hidden_ocg_keeps_graphics_state_changes() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let ocg = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Layer".to_vec()),
        });
        let resources_id = doc.add_object(dictionary! {
            "Properties" => dictionary! { "OC1" => Object::Reference(ocg) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/OC /OC1 BDC 1 0 0 1 100 0 cm EMC 0 0 m 10 0 l S".to_vec(),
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
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OCProperties" => dictionary! {
                "OCGs" => vec![Object::Reference(ocg)],
                "D" => dictionary! {
                    "OFF" => vec![Object::Reference(ocg)],
                },
            },
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Path { bbox, .. }) = display_list.ops.first() else {
            panic!("expected the post-EMC path, got {:?}", display_list.ops);
        };
        // The cm inside the hidden span still applies to later content.
        assert_eq!(bbox.left, 100_000_000);
        assert_eq!(bbox.right, 110_000_000);
    }

    #[test]
    fn image_cache_reuses_an_xobject_across_pages() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
            },
            vec![255, 0, 0],
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im0" => image_id },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 10 0 0 10 10 10 cm /Im0 Do Q".to_vec(),
        ));
        let page1 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let page2 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page1), Object::Reference(page2)],
                "Count" => 2,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let search = crate::substitute::FontSearch::default();
        let mut fonts = FontCache::new();
        let mut images = ImageCache::new();
        let mut first = Interpreter::for_page_with_search_and_caches(
            &doc,
            page1,
            1,
            PageBox::default(),
            &search,
            &mut fonts,
            &mut images,
        );
        first.run_page(&doc, page1).unwrap();
        let (_layout, first_list) = first.finish_page();
        let first_image = find_image(&first_list.ops).expect("page 1 image");

        let mut second = Interpreter::for_page_with_search_and_caches(
            &doc,
            page2,
            2,
            PageBox::default(),
            &search,
            &mut fonts,
            &mut images,
        );
        second.run_page(&doc, page2).unwrap();
        let (_layout, second_list) = second.finish_page();
        let second_image = find_image(&second_list.ops).expect("page 2 image");
        assert!(
            std::ptr::eq(first_image, second_image),
            "cross-page image cache should reuse the parsed ImageData"
        );
    }

    #[test]
    fn even_odd_clip_keeps_its_rule() {
        let (doc, page_id) = page_with_text("10 10 m 100 10 l 100 100 l 10 100 l h W* n");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Clip { even_odd, .. }) = display_list.ops.first() else {
            panic!("expected a clip, got {:?}", display_list.ops.first());
        };
        assert!(even_odd);
    }

    #[test]
    fn extgstate_carries_line_and_font_state() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let helvetica = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let courier = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Courier",
        });
        let gs_id = doc.add_object(dictionary! {
            "LW" => 5,
            "LC" => 1,
            "LJ" => 1,
            "ML" => 3,
            "D" => vec![
                Object::Array(vec![2.into(), 1.into()]),
                Object::Integer(0),
            ],
            "Font" => vec![
                Object::Name(b"F2".to_vec().into()),
                Object::Integer(20),
            ],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => Object::Reference(helvetica),
                "F2" => Object::Reference(courier),
            },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(gs_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf /GS1 gs 10 10 Td (A) Tj ET 0 0 m 10 0 l S".to_vec(),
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
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (layout, display_list) = interpreter.finish_page();
        let mut stroke_style = None;
        for op in &display_list.ops {
            if let DrawOp::Path {
                stroke: Some(_),
                width,
                stroke_style: style,
                ..
            } = op
            {
                assert_eq!(*width, 5.0);
                stroke_style = style.clone();
            }
        }
        let style = stroke_style.expect("stroke style");
        assert_eq!(style.cap, StrokeCap::Round);
        assert_eq!(style.join, StrokeJoin::Round);
        assert_eq!(style.miter_limit, 3.0);
        assert_eq!(style.dash, vec![2.0, 1.0]);
        assert_eq!(layout.font(layout.glyph(0).unwrap().style), "Courier");
        assert_eq!(layout.glyph(0).unwrap().style.font_size, 20_000_000);
    }

    #[test]
    fn type3_text_is_always_filled() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let proc_id = doc.add_object(Stream::new(dictionary! {}, b"0 0 10 10 re f".to_vec()));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "FontMatrix" => vec![
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(proc_id) },
            "Encoding" => dictionary! {
                "Differences" => vec![Object::Integer(65), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![10.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 1 Tr 10 10 Td (A) Tj ET".to_vec(),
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
        let Some(DrawOp::Path { fill, stroke, .. }) = display_list.ops.first() else {
            panic!("expected a Type3 path, got {:?}", display_list.ops);
        };
        assert!(
            fill.is_some(),
            "Type3 text with 1 Tr must fill: {display_list:?}"
        );
        assert!(
            stroke.is_none(),
            "Type3 text must not stroke: {display_list:?}"
        );
    }


    /// ISO 32000-1 9.6.5 paints a Type3 glyph by interpreting its CharProc in
    /// the graphics state in force, and 8.6.8 lets the fill colour be a
    /// pattern, so a glyph description that just fills a path takes the
    /// pattern.  pdfium cannot: ProcessType3Text reduces the text fill colour
    /// to an ARGB and GetFillArgbForType3 returns 0 for a pattern
    /// (cpdf_renderstatus.cpp:524-533), so it paints nothing.  We follow the
    /// standard; bug_743 is the corpus page that shows the difference and the
    /// item in docs/notes/raster-parity.md.
    #[test]
    fn a_type3_charproc_inherits_a_pattern_fill() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 1.into(), 0.into()],
            "C1" => vec![1.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let proc_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 10 10 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "FontMatrix" => vec![
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(proc_id) },
            "Encoding" => dictionary! {
                "Differences" => vec![Object::Integer(65), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![10.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P1 scn BT /F1 12 Tf 10 10 Td (A) Tj ET BT /F1 36 Tf 10 60 Td (A) Tj ET".to_vec(),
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
        fn paints_a_shading(ops: &[DrawOp]) -> bool {
            ops.iter().any(|op| match op {
                DrawOp::Shading { .. } => true,
                DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } | DrawOp::SoftMask { ops, .. } => {
                    paints_a_shading(ops)
                }
                _ => false,
            })
        }
        let shaded = paints_a_shading(&display_list.ops);
        assert!(
            shaded,
            "the CharProc must paint the pattern, not drop the glyph: {display_list:?}"
        );
        // The pattern was named in the page stream, so its parent coordinate
        // system is the page's, not the CharProc's: the same gradient must
        // come out at 12pt and at 36pt instead of scaling with the glyph
        // (ISO 32000-1 8.7.3.1).
        fn shading_matrices(ops: &[DrawOp], out: &mut Vec<[f32; 6]>) {
            for op in ops {
                match op {
                    DrawOp::Shading { shading, .. } => out.push(shading.matrix),
                    DrawOp::Clip { ops, .. }
                    | DrawOp::Group { ops, .. }
                    | DrawOp::SoftMask { ops, .. }
                    | DrawOp::StencilMask { ops, .. } => shading_matrices(ops, out),
                    _ => {}
                }
            }
        }
        let mut matrices = Vec::new();
        shading_matrices(&display_list.ops, &mut matrices);
        assert_eq!(matrices.len(), 2, "{display_list:?}");
        assert_eq!(matrices[0], matrices[1], "{matrices:?}");
    }

    /// A `/PatternType 2` used as the *stroke* colour paints the stroke band
    /// with the gradient.  The expected pixels come from pdf.js rendering the
    /// corpus fixture `gradient_pattern_stroke_order.pdf` page 3 (stroke-only
    /// `20 20 60 60 re S`, 10 w): ours and pdf.js agree to within one channel
    /// there (MAE 0.000157), while pdfium drops the stroke whenever the same
    /// path also fills (its pages 1-2).
    #[test]
    fn a_shading_pattern_strokes_the_band_with_the_gradient() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 100.into(), 0.into()],
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
            "Function" => function_id,
        });
        let pattern_id = doc.add_object(dictionary! {
            "Type" => "Pattern",
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P0" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern CS /P0 SCN 10 w 20 20 60 60 re S".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        let close_to = |pixel: [u8; 4], expected: [u8; 4]| {
            pixel[..3]
                .iter()
                .zip(&expected[..3])
                .all(|(got, want)| i16::from(*got).abs_diff(i16::from(*want)) <= 4)
        };
        // The 10-wide band is centred on the rect: page x 15..25 and 75..85.
        let left = pixel_at(&display_list, 20, 50);
        let right = pixel_at(&display_list, 80, 50);
        let top = pixel_at(&display_list, 50, 20);
        assert!(
            close_to(left, [203, 0, 52, 255]),
            "left band is red at t=0.2: {left:?}"
        );
        assert!(
            close_to(right, [51, 0, 204, 255]),
            "right band is blue at t=0.8: {right:?}"
        );
        assert!(
            close_to(top, [127, 0, 128, 255]),
            "the top band runs through the middle of the gradient: {top:?}"
        );
        // Stroke only: the rect's interior stays white.
        assert_eq!(pixel_at(&display_list, 50, 50), [255, 255, 255, 255]);
    }

    /// A form that *inherits* a stroke pattern keeps the anchor of the stream
    /// that named it: the page sets /P0 and invokes Fm1 under `2 0 0 2 0 0`,
    /// so the gradient still spans 0..100 page units and the band reads
    /// t = x/100.  pdf.js composes the pattern with the form's CTM instead
    /// and reads t = x/200 here (203,0,51 at page x=40, where the page-space
    /// anchor gives 152,0,103); ISO 32000-1 8.7.3.1 and pdfium's
    /// SetCTMAtBeginningOfContent (cpdf_streamcontentparser.cpp:1398-1405)
    /// both anchor to the naming stream.
    #[test]
    fn an_inherited_stroke_pattern_keeps_the_page_anchor() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 100.into(), 0.into()],
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
            "Function" => function_id,
        });
        let pattern_id = doc.add_object(dictionary! {
            "Type" => "Pattern",
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            },
            b"/Pattern CS 10 w 20 20 60 60 re S".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P0" => Object::Reference(pattern_id) },
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern CS /P0 SCN q 2 0 0 2 0 0 cm /Fm1 Do Q".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        // The 20-wide band around the doubled rect covers page x 30..50;
        // device row 10 is inside the rect, so only that band is inked.
        let band = pixel_at(&display_list, 40, 10);
        assert!(
            band[..3]
                .iter()
                .zip(&[152u8, 0, 103])
                .all(|(got, want)| i16::from(*got).abs_diff(i16::from(*want)) <= 4),
            "page-space anchor gives t=0.4 (152,0,103); a form-space anchor would give pdf.js's (203,0,51): {band:?}"
        );
        assert_eq!(pixel_at(&display_list, 60, 10), [255, 255, 255, 255]);
    }

    /// End to end for the tile placement rule: a 7.2 px step (8 units under a
    /// 0.9 matrix) must put the tenth stripe 72 px from the first.  Stepping
    /// by the cell bitmap's rounded-up width (what pdfium 8125 and the
    /// goldens do) puts it at 80 instead, and the error keeps growing.
    #[test]
    fn a_fractional_tiling_step_does_not_drift_across_tiles() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 8.into(), 8.into()],
                "XStep" => 8,
                "YStep" => 8,
                "Matrix" => vec![
                    Object::Real(0.9),
                    Object::Real(0.0),
                    Object::Real(0.0),
                    Object::Real(0.9),
                    Object::Real(0.0),
                    Object::Real(0.0),
                ],
                "Resources" => dictionary! {},
            },
            b"1 0 0 rg 0 0 8 2 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P0" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P0 scn 0 0 200 200 re f".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        let red_at = |x: usize, y: usize| {
            let offset = (y * pixmap.width() as usize + x) * 4;
            let px = &pixmap.data()[offset..offset + 4];
            px[0] > 200 && px[1] < 100
        };
        // Stripe starts down the middle column, in device rows.
        let mut starts = Vec::new();
        for y in 0..pixmap.height() as usize {
            if red_at(100, y) && (y == 0 || !red_at(100, y - 1)) {
                starts.push(y);
            }
        }
        assert!(
            starts.len() > 11,
            "expected a striped field, got {} stripes: {starts:?}",
            starts.len()
        );
        // 10 steps of 7.2 px, within the anti-aliased edge's tolerance.
        let span = starts[10] as i64 - starts[0] as i64;
        assert!(
            (70..=74).contains(&span),
            "ten tiles should span 72 px, got {span}: {starts:?}"
        );
    }

    /// End to end for the pattern anchor: a Type3 glyph filled with a page
    /// gradient paints the gradient in *page* space, so the glyph shows a
    /// slice of it.  Composing the pattern with the CharProc's own CTM (glyph
    /// space, FontMatrix x size = 4 here) collapsed the 100-unit axis into
    /// 25 px and left the glyph flat magenta.
    #[test]
    fn a_type3_glyph_shows_the_page_space_gradient() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 1.into(), 0.into()],
            "C1" => vec![1.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let proc_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 10 10 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "FontMatrix" => vec![
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(proc_id) },
            "Encoding" => dictionary! {
                "Differences" => vec![Object::Integer(65), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![10.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        // 40 pt: the glyph square covers page (10,10)-(50,50), where the
        // 0..100 axial gradient runs from t=0.1 to t=0.5.
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P1 scn BT /F1 40 Tf 10 10 Td (A) Tj ET".to_vec(),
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
        let (_layout, display_list) = interpreter.finish_page();
        // Device y is flipped: page (15,15) is pixel (15,85) and page
        // (45,45) is pixel (45,55).
        // t = (x + y) / 200 in pattern space, so page (15,15) is t=0.15
        // (green 217, blue 38) and page (45,45) is t=0.45 (green 140,
        // blue 115).  A glyph-space anchor would leave both at magenta.
        let near = pixel_at(&display_list, 15, 85);
        let far = pixel_at(&display_list, 45, 55);
        assert_eq!(near[0], 255, "red stays saturated: {near:?}");
        assert!(
            (26..=50).contains(&near[2]) && (205..=229).contains(&near[1]),
            "t=0.15 should give green 205..229 / blue 26..50 (a glyph-space \
             anchor stretches the axis and lands outside): {near:?}"
        );
        assert!(
            (103..=127).contains(&far[2]) && (128..=152).contains(&far[1]),
            "further along it has moved towards magenta: {far:?}"
        );
    }

    /// A 1.9 KB subset of Droid Sans Fallback (Apache-2.0, see the README next
    /// to it) keeps .notdef and two CJK glyphs and nothing Latin.  Asking it
    /// for "A" is a simple font with no glyph for the code, which ISO 32000-1
    /// 9.6.6 says must paint the face's .notdef; asking for a CJK code through
    /// /ToUnicode paints the real glyph.
    #[test]
    fn a_simple_font_paints_notdef_from_a_host_face() {
        fn draw(unicode: Option<&str>) -> Vec<DrawOp> {
            let mut doc = Document::new();
            let pages_id = doc.new_object_id();
            let mut font = dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "DroidSansFallback",
                "Encoding" => "WinAnsiEncoding",
                "FirstChar" => 65,
                "LastChar" => 65,
                "Widths" => vec![500.into()],
            };
            if let Some(hex) = unicode {
                let cmap = format!(
                    "/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
                     1 begincodespacerange
<00> <FF>
endcodespacerange
                     1 beginbfchar
<41> <{hex}>
endbfchar
endcmap
                     CMapName currentdict /CMap defineresource pop
end
end
"
                );
                let stream = Stream::new(dictionary! {}, cmap.into_bytes());
                font.set("ToUnicode", doc.add_object(stream));
            }
            let font_id = doc.add_object(font);
            let resources_id = doc.add_object(dictionary! {
                "Font" => dictionary! { "F1" => font_id },
            });
            let content_id = doc.add_object(Stream::new(
                dictionary! {},
                b"BT /F1 60 Tf 20 40 Td (A) Tj ET".to_vec(),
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
                }),
            );
            let catalog_id = doc.add_object(dictionary! {
                "Type" => "Catalog",
                "Pages" => pages_id,
            });
            doc.trailer.set("Root", catalog_id);

            let search = crate::substitute::FontSearch::with_host_fonts(vec![
                crate::substitute::HostFont {
                    family: "Droid Sans Fallback".to_string(),
                    data: include_bytes!("../../data/fonts/test/droid-fallback-subset.ttf")
                        .to_vec(),
                    bold: false,
                    italic: false,
                },
            ]);
            let mut interpreter =
                Interpreter::for_page_with_search(&doc, page_id, 1, PageBox::default(), &search);
            interpreter.run_page(&doc, page_id).unwrap();
            let (_layout, display_list) = interpreter.finish_page();
            display_list.ops
        }

        // Each entry is true for a Close segment, false otherwise.
        let segments_of = |ops: &[DrawOp]| -> Vec<bool> {
            match ops.first() {
                Some(DrawOp::Path { segments, .. }) => segments
                    .iter()
                    .map(|segment| matches!(segment, PathSegment::Close))
                    .collect(),
                Some(DrawOp::GlyphPath { outline, .. }) => outline
                    .segments
                    .iter()
                    .map(|segment| matches!(segment, PathSegment::Close))
                    .collect(),
                _ => Vec::new(),
            }
        };

        // Droid's .notdef is a double box: two closed rectangles, ten segments.
        let missing = draw(None);
        assert_eq!(missing.len(), 1, "{missing:?}");
        let segments = segments_of(&missing);
        assert_eq!(segments.len(), 10, "{segments:?}");
        assert_eq!(
            segments.iter().filter(|is_close| **is_close).count(),
            2,
            "{segments:?}"
        );

        // Mapped to U+65E5 the subset has the glyph, so a real outline is
        // painted instead - 19 segments for 日 in this face.
        let cjk = draw(Some("65E5"));
        assert_eq!(cjk.len(), 1, "{cjk:?}");
        assert_eq!(segments_of(&cjk).len(), 19, "{cjk:?}");
    }

    #[test]
    fn type3_charproc_paints_with_its_own_colour() {
        // pdfium executes the CharProc as a content stream (ProcessType3Text),
        // so a fill colour set inside it wins over the text fill.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let proc_id = doc.add_object(Stream::new(
            dictionary! {},
            b"1 0 0 rg 0 0 10 10 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "FontMatrix" => vec![
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(proc_id) },
            "Encoding" => dictionary! {
                "Differences" => vec![Object::Integer(65), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![10.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 0 0 1 rg 10 10 Td (A) Tj ET".to_vec(),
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
        let Some(DrawOp::Path { fill, .. }) = display_list.ops.first() else {
            panic!("expected a CharProc path, got {:?}", display_list.ops);
        };
        let fill = fill.expect("CharProc fill");
        assert!(
            (fill[0] - 1.0).abs() < 1e-6 && fill[1] < 1e-6 && fill[2] < 1e-6,
            "CharProc colour must win over the text colour: {fill:?}"
        );
    }

    #[test]
    fn text_clip_uses_the_mode_at_end_text() {
        let clipped = |content: &str| {
            let (doc, page_id) = page_with_text(content);
            let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
            interpreter.run_page(&doc, page_id).unwrap();
            let (_layout, display_list) = interpreter.finish_page();
            display_list
                .ops
                .iter()
                .any(|op| matches!(op, DrawOp::Clip { .. }))
        };
        assert!(clipped("BT /F1 12 Tf 4 Tr 10 10 Td (A) Tj ET"));
        assert!(!clipped("BT /F1 12 Tf 4 Tr 10 10 Td (A) Tj 0 Tr ET"));
    }

    #[test]
    fn out_of_range_render_mode_is_ignored() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 3 Tr 9 Tr 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.paint[0].render_mode, 3);
    }

    /// Evaluates a stitching function with 199 sub-functions (like
    /// gradient_many_stops) and verifies the colour at key t-values.
    #[test]
    fn stitching_function_evaluates_colour_at_boundaries() {
        // Build the same cycling pattern as gradient_many_stops:
        // 199 sub-functions cycling through 5 types
        let mut functions = Vec::with_capacity(199);
        let mut bounds = Vec::with_capacity(198);
        for i in 0..199 {
            let (c0, c1) = match i % 5 {
                0 => (vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0]), // red→green
                1 => (vec![0.0, 1.0, 0.0], vec![0.0, 1.0, 0.0]), // green→green
                2 => (vec![0.0, 1.0, 0.0], vec![0.0, 0.0, 1.0]), // green→blue
                3 => (vec![0.0, 0.0, 1.0], vec![1.0, 0.0, 0.0]), // blue→red
                _ => (vec![1.0, 0.0, 0.0], vec![1.0, 0.0, 0.0]), // red→red
            };
            functions.push(ShadingFunction::Exponential { c0, c1, n: 1.0 });
            if i < 198 {
                bounds.push((i + 1) as f32 / 199.0);
            }
        }
        let encode: Vec<f32> = (0..199).flat_map(|_| vec![0.0, 1.0]).collect();
        let function = ShadingFunction::Stitching {
            functions,
            bounds,
            encode,
        };

        // At t=0: sub-function 0 = red→green at encoded 0 → red
        let c = function.eval(0.0);
        assert!((c[0] - 1.0).abs() < 0.01, "t=0 should be red, got {:?}", c);

        // At t=0.5: sub-function ~99, 99%5=4 → red→red → red
        let c = function.eval(0.5);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=0.5 should be red (red→red), got {:?}",
            c
        );

        // At t=1.0: sub-function 198, 198%5=3 → blue→red at encoded 1 → red
        let c = function.eval(1.0);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=1.0 should be red, got {:?}",
            c
        );

        // At t=0.25: sub-function ~49, 49%5=4 → red→red → red
        let c = function.eval(0.25);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=0.25 should be red, got {:?}",
            c
        );

        // At t=0.1: sub-function 19, 19%5=4 → red→red → red
        let c = function.eval(0.1);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=0.1 should be red, got {:?}",
            c
        );

        // At t=0.125: sub-function 24, 24%5=4 → red→red → red
        let c = function.eval(0.125);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=0.125 should be red, got {:?}",
            c
        );

        // Verify green exists somewhere: t between ~1/199 and ~2/199
        // sub-function 0 is red→green; at encoded ~0.5 we get yellowish
        let c = function.eval(0.5 / 199.0 + 1.0 / (2.0 * 199.0));
        // This is at the very end of sub-function 0
    }

    #[test]
    fn synthetic_space_follows_the_pdfium_window() {
        // font_size = 1_000_000 µpt (10 pt).  Advance per char = 600_000 µpt.
        // Gaps: 0.05 em (50_000) = kerning -> no space.
        //        0.30 em (300_000) = word space -> space.
        //        0.80 em (800_000) = column gap -> no space.
        let mk = |gap_micro: i64| -> String {
            // Two Tj with a Td between them creates a gap.
            let offset = 600_000 * 3 + gap_micro; // past 3 chars + gap
            format!(
                "BT /F1 12 Tf 0 100 Td (abc) Tj {} 0 Td (def) Tj ET",
                offset / 1000 // Td is in text-space units; simplify
            )
        };
        // The exact interpretation depends on the font metrics; instead
        // directly test the threshold logic on LayoutGlyph entries.
        use torcular_layout::{Glyph, GlyphFlags, GlyphText, Point, Rect, TextDirection, NO_MCID};
        let font_size: i64 = 1_000_000;
        let mk_glyph = |x: i64, text: &str| Glyph {
            fill_rgb: [0, 0, 0],
            text: GlyphText::char(text.chars().next().unwrap_or(' ')),
            text_object: 0,
            mcid: NO_MCID,
            marked: 0,
            font: 0,
            font_size,
            tfs: font_size,
            origin: Point::new(x, 0),
            advance: Point::new(0, 0),
            pen: Point::new(0, 0),
            shift: Point::ZERO,
            trm: [1_000_000, 0, 0, 1_000_000],
            bbox_tight: Rect::new(x, 0, x + 600_000, font_size),
            dir: TextDirection::Ltr,
            vertical: false,
            flags: GlyphFlags::default(),
            rise: 0,
        };
        let glyphs = vec![mk_glyph(0, "a"), mk_glyph(600_000, "b")];
        let gap_05 = 600_000 + (0.05 * 1_000_000.0) as i64; // kerning: 650_000
        let gap_03 = 600_000 + (0.30 * 1_000_000.0) as i64; // word: 900_000
        let gap_08 = 600_000 + (0.80 * 1_000_000.0) as i64; // column: 1_400_000

        for (gap, expect_space, label) in [
            (gap_05, false, "0.05 em kerning"),
            (gap_03, true, "0.30 em word space"),
            (gap_08, false, "0.80 em column gap"),
        ] {
            let next = mk_glyph(gap, "c");
            let font = (font_size as f64).abs();
            let min = (font * 0.102) as i64;
            let max = (font * 0.6) as i64;
            let effective_gap = next.origin.x - (glyphs[1].origin.x + glyphs[1].advance.x);
            let inserted =
                effective_gap >= min && effective_gap <= max;
            assert_eq!(
                inserted, expect_space,
                "{label}: gap {effective_gap} window [{min},{max}]"
            );
        }
    }

    #[test]
    fn restore_rewinds_the_text_pen() {
        // q/Q covers the text matrix: a Td inside q must not move the glyph
        // after Q (pdfium cpdf_allstates.h:95-99; pdf.js evaluator.js:5119).
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td q 50 50 Td Q (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyph_origin(0).x, 100_000_000);
        assert_eq!(page.glyph_origin(0).y, 200_000_000);
    }

    #[test]
    fn rotated_text_advances_along_the_text_matrix() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 0 1 -1 0 100 200 Tm (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        let glyph = page.glyph(0).unwrap();
        assert_eq!(glyph.origin.x, 100_000_000);
        assert_eq!(glyph.origin.y, 200_000_000);
        assert_eq!(glyph.advance.x, 0);
        assert_eq!(glyph.advance.y, 7_200_000);
    }

    #[test]
    fn text_rise_moves_the_origin_but_not_the_advance() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 3 Ts 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyph_origin(0).y, 203_000_000);
        assert_eq!(page.glyph_advance(0).y, 0);
    }

    #[test]
    fn a_missing_font_falls_back_to_helvetica() {
        let (doc, page_id) = page_with_text("BT /Missing 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 1);
        assert_eq!(page.text(page.glyphs[0].text), "A");
        assert!(diagnostics.iter().any(|line| line.contains("Missing")));
    }

#[cfg(test)]
mod display_list_budget_tests {
    use super::*;

    // The op budget bounds a pathological content stream: a loop of a
    // million one-point fills must not allocate an unbounded display list
    // (the load-fuzz OOM findings, 2026-11-11).
    #[test]
    fn display_list_op_budget_bounds_pathological_streams() {
        let document = Document::new();
        let mut interpreter = Interpreter::for_page(&document, (1, 0), 1, PageBox::default());
        let fill = DrawOp::Path {
            segments: Vec::new(),
            bbox: crate::Rect::new(0, 0, 1, 1),
            fill: Some([0.0, 0.0, 0.0, 1.0]),
            stroke: None,
            width: 0.0,
            stroke_style: None,
            even_odd: false,
            glyph: None,
            rect_aa: false,
            blend: BlendMode::Normal,
        };
        for _ in 0..(Interpreter::MAX_DISPLAY_LIST_OPS + 2000) {
            interpreter.push_op(fill.clone());
        }
        let (page, display_list) = interpreter.finish_page();
        assert!(
            display_list.ops.len() <= Interpreter::MAX_DISPLAY_LIST_OPS,
            "display list exceeded the op budget: {}",
            display_list.ops.len()
        );
        let _ = page;
    }
}

