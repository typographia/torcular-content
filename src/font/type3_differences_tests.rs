    use super::*;
    use torcular_syntax::lopdf::dictionary;
    use torcular_syntax::lopdf::Dictionary;
    use torcular_syntax::Stream;

    // pdf.js ContentStream*Type3insideType3.pdf: /Differences [97/rect/triangle]
    // — neither name is in the standard AGL, so text must keep the char-code
    // identity ("a"/"b"), not map "triangle" to U+25B3.
    #[test]
    fn type3_unknown_differences_names_keep_char_code_text() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let rect_id = doc.add_object(Stream::new(dictionary! {}, b"1000 0 d0".to_vec()));
        let triangle_id = doc.add_object(Stream::new(dictionary! {}, b"1000 0 d0".to_vec()));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "Name" => "FType3A",
            "Widths" => vec![1000.into(), 1000.into()],
            "FontBBox" => vec![0.into(), 0.into(), 750.into(), 750.into()],
            "FontMatrix" => vec![0.01.into(), 0.0.into(), 0.0.into(), 0.01.into(), 0.0.into(), 0.0.into()],
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![97.into(), Object::Name(b"rect".to_vec().into()), Object::Name(b"triangle".to_vec().into())],
            },
            "CharProcs" => dictionary! {
                "rect" => Object::Reference(rect_id),
                "triangle" => Object::Reference(triangle_id),
            },
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(97, 1), "a");
        assert_eq!(font.decode(98, 1), "b");
    }
