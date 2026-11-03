# Predefined CMap data

The binary CMaps in this directory are shipped with pdf.js under
`external/bcmaps`: `UniGB-UTF16-H/V`, `90ms-RKSJ-H/V`, `90pv-RKSJ-H/V`,
`GBK-EUC-H`, and the Adobe collection reverse maps `Adobe-Japan1-UCS2`,
`Adobe-GB1-UCS2`, `Adobe-CNS1-UCS2` and `Adobe-Korea1-UCS2`.  They are © 1990-2009 Adobe Systems
Incorporated and are redistributed under the BSD-style licence in `LICENSE`.
They let Torcular map source codes to CIDs for the predefined
`UniGB-UTF16-H/V`, `90ms-RKSJ-H/V`, `90pv-RKSJ-H/V` and `GBK-EUC-H` encodings,
and map Adobe collection CIDs back to Unicode when a Type0 font has no
`/ToUnicode` stream.
