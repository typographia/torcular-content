// The bundled CJK faces resolve SimSun/STKaiti with NO system fonts and
// NO directories — pure bundle (the cjk-bundled-fonts feature).
use torcular_content::substitute::{CjkCharset, FontSearch};

#[cfg(feature = "cjk-bundled-fonts")]
#[test]
fn cjk_bundle_resolves_without_host_fonts() {
    let search = FontSearch::new(Vec::new(), false, true);
    for family in ["SimSun", "STKaiti", "NSimSun"] {
        let mut request = torcular_content::FontRequest::from_base_font(family);
        // A CJK name takes the CJK path only when the font is GBK-encoded.
        request.cjk = CjkCharset::Gb;
        let found = search.resolve(&request);
        assert!(
            found.is_some(),
            "{family} must resolve from the bundled CJK face"
        );
        // pdfium's Linux GB table starts with AR PL UMing CN Light
        // (fx_linux_impl.cpp:36-40), which is bundled for this gate.
        let resolved = found.as_ref().map(|f| f.family.as_str()).unwrap_or("");
        assert!(
            resolved.contains("AR PL UMing"),
            "{family} resolved to {resolved}"
        );
    }
}
