// The bundled CJK faces resolve SimSun/STKaiti with NO system fonts and
// NO directories — pure bundle (the cjk-bundled-fonts feature).
use torcular_content::substitute::FontSearch;

#[cfg(feature = "cjk-bundled-fonts")]
#[test]
fn cjk_bundle_resolves_without_host_fonts() {
    let search = FontSearch::new(Vec::new(), false, true);
    for family in ["SimSun", "STKaiti", "NSimSun"] {
        let request = torcular_content::FontRequest::from_base_font(family);
        let found = search.resolve(&request);
        assert!(
            found.is_some(),
            "{family} must resolve from the bundled CJK face"
        );
        let family = found.as_ref().map(|f| f.family.as_str()).unwrap_or("");
        assert!(
            family.contains("Noto Serif CJK"),
            "{family} resolved to {family}"
        );
    }
}
