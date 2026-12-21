    use super::*;

    #[test]
    fn cal_rgb_matches_pdfium_native_conversion() {
        // redact_inherited_colorspace: /CalRGB with the default-ish
        // WhitePoint [0.9505 1 1.089]; pdfium renders (1 0 0) as
        // (255, 0, 66) through its 1023-entry table — the piecewise
        // formula lands one level above (67).
        let space = parse_color_space(
            &Document::new(),
            &Object::Array(vec![
                Object::Name(b"CalRGB".to_vec().into()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![
                        0.9505.into(),
                        1.0.into(),
                        1.089.into(),
                    ],
                }),
            ]),
        )
        .expect("CalRGB must parse");
        let rgb = space.to_rgba(&[1.0, 0.0, 0.0]);
        assert!((rgb[2] * 255.0 - 67.0).abs() < 1.5, "{rgb:?}");
        assert!(rgb[0] > 0.999);
        assert!(rgb[1] < 0.001);
    }

    #[test]
    fn cal_rgb_extreme_white_point_follows_pdfium() {
        // colorspace.pdf: WhitePoint [0.5 1 0.5], Gamma [2.2 2.2 2.2];
        // pdfium renders (0.4 0.3 0.2) as (0, 10, 73).
        let space = parse_color_space(
            &Document::new(),
            &Object::Array(vec![
                Object::Name(b"CalRGB".to_vec().into()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![0.5.into(), 1.0.into(), 0.5.into()],
                    "Gamma" => vec![
                        2.2.into(),
                        2.2.into(),
                        2.2.into(),
                    ],
                }),
            ]),
        )
        .expect("CalRGB must parse");
        let rgb = space.to_rgba(&[0.4, 0.3, 0.2]);
        let byte = |value: f32| (value * 255.0).round() as i32;
        assert!((byte(rgb[0]) - 0).abs() <= 1, "{rgb:?}");
        assert!((byte(rgb[1]) - 10).abs() <= 1, "{rgb:?}");
        assert!((byte(rgb[2]) - 73).abs() <= 1, "{rgb:?}");
    }

    #[test]
    fn cpvt_division_points_follow_the_reference_table() {
        // Latin and digit runs stay whole.
        assert!(!cpvt_need_division('a', 'b'));
        assert!(!cpvt_need_division('1', 'a'));
        // Punctuation sticks to the word before it and space to either side.
        assert!(!cpvt_need_division('a', ','));
        assert!(!cpvt_need_division('a', ' '));
        assert!(cpvt_need_division(' ', 'b'));
        assert!(cpvt_need_division('?', 'b'));
        // A connective (comma, hyphen, dot, slash) never breaks either side.
        assert!(!cpvt_need_division(',', 'b'));
        assert!(!cpvt_need_division('a', '-'));
        // Currency prefixes belong to what follows.
        assert!(!cpvt_need_division('$', '1'));
        // CJK breaks between characters and at script boundaries.
        assert!(cpvt_need_division('你', '好'));
        assert!(cpvt_need_division('你', 'a'));
        assert!(cpvt_need_division('a', '你'));
    }

    fn split_text(text: &str, width: f64, advance: f64) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        cpvt_split_lines(&chars, width, |_| advance)
            .into_iter()
            .map(|range| chars[range].iter().collect())
            .collect()
    }

    #[test]
    fn cpvt_lines_break_at_division_points_not_between_words() {
        // Four characters fit: the overflow at "d" rewinds to the space,
        // which stays on the first line (cpvt_section.cpp:630-655).
        assert_eq!(split_text("abc def", 45.0, 10.0), vec!["abc ", "def"]);
        // With no division point to rewind to, CPVT splits the word itself.
        assert_eq!(split_text("abcdef", 25.0, 10.0), vec!["ab", "cd", "ef"]);
    }

    #[test]
    fn cpvt_lines_break_between_cjk_characters() {
        assert_eq!(split_text("你好世界", 25.0, 10.0), vec!["你好", "世界"]);
        // An opening bracket binds to the character after it.
        assert_eq!(split_text("x (yz", 25.0, 10.0), vec!["x ", "(y", "z"]);
    }

    #[test]
    fn invalid_cal_rgb_white_point_falls_back() {
        // pdfium's GetWhitePoint rejects Yw != 1; the space falls back to
        // DeviceRGB.
        let space = parse_color_space(
            &Document::new(),
            &Object::Array(vec![
                Object::Name(b"CalRGB".to_vec().into()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![0.5.into(), 2.0.into(), 0.5.into()],
                }),
            ]),
        );
        assert!(matches!(space, Some(PdfColorSpace::Rgb { .. })));
    }
