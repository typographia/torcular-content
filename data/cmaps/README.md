# Predefined CMap data

The binary CMaps in this directory are shipped with pdf.js under
`external/bcmaps` (© 1990-2009 Adobe Systems Incorporated, BSD-style licence
in `LICENSE`).

Torcular includes the common CJK families:

- UniGB/UCS2 and UTF16 horizontal/vertical;
- UniJIS/UCS2 and UTF16, 90ms/90pv RKSJ, Adobe-Japan1-UCS2;
- UniKS/UCS2 and UTF16, Adobe-Korea1-UCS2;
- UniCNS/UCS2 and UTF16, B5/B5pc/ETen-B5, Adobe-CNS1-UCS2;
- GBK-EUC, GBKp-EUC and GBK2K horizontal/vertical.

They map source codes to CIDs for predefined Type0 encodings and map Adobe
collection CIDs back to Unicode when a font has no `/ToUnicode` stream.
CMaps not listed here still fall back to Identity for now; the full pdf.js
set can be vendored as needed.
