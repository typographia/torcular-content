# Predefined CMap data

The binary CMaps in this directory are shipped with pdf.js under
`external/bcmaps` (© 1990-2009 Adobe Systems Incorporated, BSD-style licence
in `LICENSE`).

Torcular vendors the complete pdf.js `external/bcmaps` set (168 tables):
the UniGB/UniJIS/UniKS/UniCNS Unicode CMaps, RKSJ and EUC variants, B5/
B5pc/ETen-B5, GBK/GBKp-EUC/GBK2K, the Adobe collection maps and the
remaining legacy CMaps.  `cmap::predefined` resolves every name through
its table; vertical tables inherit their horizontal counterpart.

They map source codes to CIDs for predefined Type0 encodings and map Adobe
collection CIDs back to Unicode when a font has no `/ToUnicode` stream.
Unknown names outside the Adobe set still fall back to Identity.
