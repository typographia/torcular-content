# Bundled substitute fonts

These are the unmodified Liberation Sans, Serif and Mono families, version
2.1.5, used when a PDF references a font but does not embed it and no matching
installed font is found.

They are metric-compatible with Arial, Times New Roman and Courier New.  That
covers the common `Helvetica`, `Times` and `Courier` aliases without relying on
the host's font configuration.

Source: the pinned Hayro test assets under
`refs/rust/hayro/hayro-tests/assets/` (Apache-2.0 OR MIT project; the font
files themselves carry the SIL Open Font License 1.1).  `LICENSE_LIBERATION`
is copied from that directory.

The engine does not use these fonts for the standard-14 metrics: those remain
the specification-defined PDF widths.  The files are used for glyph outlines
and for the advance widths of non-standard, non-embedded fonts such as Calibri
when no real Calibri/Carlito installation is available.

`SymbolCmapTest.ttf` is a generated test fixture (fontTools) with a single
Windows Symbol (3,0) cmap entry, 0xF021 -> `exclam`.  It is not a substitute
font; it covers the symbolic TrueType glyph-selection path (F7).

`PostNameTest.ttf` is a generated fixture whose Unicode cmap maps only
`B`; it covers the post-table glyph-name fallback for a `/Differences`
name absent from the cmap (F6).

`NotoSansSC-CID.subset.otf` is an 11-glyph subset of Noto Sans SC from
pdfium's third_party test data (SIL OFL 1.1, `LICENSE_NOTO`).  It is only a
test fixture for the sfnt-wrapped CID-keyed CFF charset mapping (F12).

Search order is documented in `crates/torcular-content/src/substitute.rs`:
explicit `--font-dir`/`TORCULAR_FONT_DIRS` directories, installed system
fonts, then these bundled files.  Set `TORCULAR_SYSTEM_FONTS=0` for a
deterministic bundled-only run, or `TORCULAR_BUNDLED_FONTS=0` to require a
real installed font.
