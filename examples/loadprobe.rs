//! Probe Document::load_mem and print the exact error.
fn main() {
    let path = std::env::args().nth(1).unwrap();
    let bytes = std::fs::read(path).unwrap();
    match torcular_syntax::PdfFile::from_bytes(bytes).document() {
        Ok(document) => {
            let pages = document.get_pages();
            println!("OK, pages: {}", pages.len());
        }
        Err(err) => println!("LOAD ERR: {err:?}"),
    }
}
