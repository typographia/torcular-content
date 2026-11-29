# Test fonts

Small, purpose-built faces that unit tests load through
`FontSearch::with_host_fonts`, so a test never depends on the machine's
installed fonts.

## `droid-fallback-subset.ttf` (1.9 KB)

A subset of **Droid Sans Fallback** (Apache License 2.0, Android Open Source
Project), rebuilt to keep glyph 0 (`.notdef`) plus U+65E5 and U+672C and
nothing else. It has no Latin at all, which is what makes it useful: asking it
for "A" is a simple font with no glyph for the code, so ISO 32000-1 9.6.6
requires the `.notdef` box, while a code that maps to U+65E5 paints a real
outline. `a_simple_font_paints_notdef_from_a_host_face` pins both.

Rebuild with fontTools (4.65 or newer) from
`/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf`:

```python
from fontTools import subset
from fontTools.ttLib import TTFont

options = subset.Options()
options.hinting = False
options.desubroutinize = True
options.name_IDs = ["*"]
options.notdef_outline = True
options.recalc_bounds = True
options.drop_tables += ["GSUB", "GPOS", "GDEF", "vhea", "vmtx"]

font = subset.load_font("DroidSansFallbackFull.ttf", options)
subsetter = subset.Subsetter(options=options)
subsetter.populate(unicodes=[0x65E5, 0x672C])
subsetter.subset(font)
font.save("droid-fallback-subset.ttf")
```

The upstream family name ("Droid Sans Fallback") is kept so the fixture reads
like a real request; the rewrite only trims the outlines.

## `noto-arabic-subset.ttf` (5.8 KB)

A subset of **Noto Sans Arabic** (SIL Open Font License, see
`../LICENSE_NOTO`) rebuilt to keep the letters of "السلام" plus the space and
`.notdef`, with GSUB/GPOS intact so the joining forms (initial/medial/final
and the lam-alef ligature) survive. Unit tests use it to pin that shaped
advances differ from summing isolated-form advances; without the layout
tables Arabic would measure like disconnected letters.

Rebuild with fontTools (4.65 or newer) from
`/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf`:

```python
from fontTools import subset

options = subset.Options()
options.hinting = False
options.desubroutinize = True
options.name_IDs = ["*"]
options.notdef_outline = True
options.recalc_bounds = True
options.layout_features = ["*"]

font = subset.load_font("NotoSansArabic-Regular.ttf", options)
subsetter = subset.Subsetter(options=options)
subsetter.populate(text="\u0627\u0644\u0633\u0645 ")
subsetter.subset(font)
font.save("noto-arabic-subset.ttf")
```

## `noto-serif-fi-liga-subset.otf` (2.7 KB)

A subset of **Noto Serif CJK SC** (SIL Open Font License, see
`../LICENSE_NOTO`) keeping only `f`, `i`, `.notdef` and the `liga` glyph those
two characters substitute to.  A test uses it to pin that a run the shaper
rewrites (one glyph for two characters) is *not* written as a TJ adjustment
array; the write-back keeps a plain `Tj` for it.

Rebuild with fontTools (4.65 or newer) from `../NotoSerifCJKsc-Regular.otf`:

```sh
python3 -m fontTools.subset NotoSerifCJKsc-Regular.otf \
    --text=fi --layout-features=liga \
    --output-file=noto-serif-fi-liga-subset.otf
```
