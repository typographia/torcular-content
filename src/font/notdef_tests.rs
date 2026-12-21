    use super::notdef_gate;

    #[test]
    fn a_missing_glyph_marks_simple_fonts_only() {
        // ISO 32000-1 9.6.6: simple fonts paint .notdef, composite fonts do
        // not (pdfium leaves them blank); TORCULAR_NOTDEF asks for the mark in
        // both cases.
        assert!(notdef_gate(false, false));
        assert!(notdef_gate(false, true));
        assert!(!notdef_gate(true, false));
        assert!(notdef_gate(true, true));
    }

