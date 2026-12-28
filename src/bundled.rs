//! Brotli-compressed copies of the bundled fonts and predefined CMaps.
//!
//! The assets are stored as a few concatenated brotli streams instead of raw
//! `include_bytes!` data, which keeps the wasm bundle roughly 3.5 MiB smaller.
//! Each accessor inflates its group on demand and returns only the requested
//! slice; callers cache parsed fonts/CMaps, so decompression runs at most once
//! per resolved face or CMap.

use std::io::Read;

include!(concat!(env!("OUT_DIR"), "/bundled_assets.rs"));

fn decompress(compressed: &[u8]) -> Option<Vec<u8>> {
    let mut reader = brotli_decompressor::Decompressor::new(compressed, 4096);
    let mut output = Vec::new();
    reader.read_to_end(&mut output).ok()?;
    Some(output)
}

fn slice(asset: Option<(&'static [u8], u32, u32)>) -> Option<Vec<u8>> {
    let (group, offset, len) = asset?;
    let data = decompress(group)?;
    let start = offset as usize;
    let end = start.checked_add(len as usize)?;
    data.get(start..end).map(<[u8]>::to_vec)
}

pub(crate) fn font_bytes(name: &str) -> Option<Vec<u8>> {
    slice(font_slice(name))
}

pub(crate) fn cmap_bytes(name: &str) -> Option<Vec<u8>> {
    slice(cmap_slice(name))
}
