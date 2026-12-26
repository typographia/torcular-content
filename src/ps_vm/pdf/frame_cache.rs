use std::sync::Arc;

use crate::ps_vm::pdf_resources::{PdfColorSpace, PdfTintFunction};
use crate::Matrix;

use super::text_state::TextSeed;
use super::LowerState;

pub(super) const FORM_FRAME_CACHE_CAPACITY: usize = 64;
pub(super) const TYPE3_FRAME_CACHE_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FrameDeps {
    pub(super) stream_ctm: bool,
    pub(super) fill_space: bool,
    pub(super) stroke_space: bool,
    pub(super) text: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrameContext {
    pub(super) active_soft_mask: bool,
    pub(super) form_depth: u8,
    pub(super) type3_depth: u8,
    pub(super) pattern_depth: u8,
    pub(super) soft_mask_depth: u8,
    pub(super) inline_scope: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameOwner {
    Form(usize),
    Type3 {
        font: usize,
        code: u32,
        scope: Option<usize>,
    },
}

#[derive(Clone, Debug)]
pub(super) struct FrameSeed {
    pub(super) stream_ctm: Matrix,
    pub(super) fill_space: PdfColorSpace,
    pub(super) stroke_space: PdfColorSpace,
    pub(super) text: TextSeed,
}

#[derive(Clone, Debug)]
pub(super) struct CachedPdfFrame {
    pub(super) owner: FrameOwner,
    pub(super) context: FrameContext,
    pub(super) deps: FrameDeps,
    pub(super) seed: FrameSeed,
    pub(super) frame_id: u32,
}

fn same_tint_function(
    left: &Option<Arc<PdfTintFunction>>,
    right: &Option<Arc<PdfTintFunction>>,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
        _ => false,
    }
}

fn same_pdf_color_space(left: &PdfColorSpace, right: &PdfColorSpace) -> bool {
    match (left, right) {
        (PdfColorSpace::Gray, PdfColorSpace::Gray)
        | (PdfColorSpace::Rgb, PdfColorSpace::Rgb)
        | (PdfColorSpace::Cmyk, PdfColorSpace::Cmyk)
        | (PdfColorSpace::Lab, PdfColorSpace::Lab) => true,
        (
            PdfColorSpace::Indexed {
                base: left_base,
                hival: left_hival,
                lookup: left_lookup,
            },
            PdfColorSpace::Indexed {
                base: right_base,
                hival: right_hival,
                lookup: right_lookup,
            },
        ) => {
            left_hival == right_hival
                && left_lookup == right_lookup
                && same_pdf_color_space(left_base, right_base)
        }
        (
            PdfColorSpace::IndexedPalette {
                base: left_base,
                palette: left_palette,
            },
            PdfColorSpace::IndexedPalette {
                base: right_base,
                palette: right_palette,
            },
        ) => {
            same_pdf_color_space(left_base, right_base)
                && (Arc::ptr_eq(left_palette, right_palette)
                    || left_palette.as_ref() == right_palette.as_ref())
        }
        (
            PdfColorSpace::Separation {
                alternate: left_alt,
                tint: left_tint,
            },
            PdfColorSpace::Separation {
                alternate: right_alt,
                tint: right_tint,
            },
        ) => same_pdf_color_space(left_alt, right_alt) && same_tint_function(left_tint, right_tint),
        (
            PdfColorSpace::DeviceN {
                count: left_count,
                alternate: left_alt,
                tint: left_tint,
            },
            PdfColorSpace::DeviceN {
                count: right_count,
                alternate: right_alt,
                tint: right_tint,
            },
        ) => {
            left_count == right_count
                && same_pdf_color_space(left_alt, right_alt)
                && same_tint_function(left_tint, right_tint)
        }
        (
            PdfColorSpace::Pattern { base: left_base },
            PdfColorSpace::Pattern { base: right_base },
        ) => match (left_base, right_base) {
            (None, None) => true,
            (Some(left), Some(right)) => same_pdf_color_space(left, right),
            _ => false,
        },
        _ => false,
    }
}

impl CachedPdfFrame {
    fn matches(
        &self,
        owner: FrameOwner,
        context: FrameContext,
        stream_ctm: Matrix,
        fill_space: &PdfColorSpace,
        stroke_space: &PdfColorSpace,
        text: TextSeed,
    ) -> bool {
        self.owner == owner
            && self.context == context
            && (!self.deps.stream_ctm || self.seed.stream_ctm == stream_ctm)
            && (!self.deps.fill_space || same_pdf_color_space(&self.seed.fill_space, fill_space))
            && (!self.deps.stroke_space
                || same_pdf_color_space(&self.seed.stroke_space, stroke_space))
            && (!self.deps.text || self.seed.text == text)
    }
}

impl LowerState {
    pub(super) fn frame_context(&self, inline_scope: bool) -> FrameContext {
        FrameContext {
            active_soft_mask: self.active_soft_mask.is_some(),
            form_depth: self.form_depth,
            type3_depth: self.type3_depth,
            pattern_depth: self.pattern_depth,
            soft_mask_depth: self.soft_mask_depth,
            inline_scope,
        }
    }

    pub(super) fn mark_frame_deps(&mut self, update: impl Fn(&mut FrameDeps)) {
        for deps in &mut self.frame_deps {
            update(deps);
        }
    }

    pub(super) fn mark_stream_ctm_dep(&mut self) {
        self.mark_frame_deps(|deps| deps.stream_ctm = true);
    }

    pub(super) fn mark_fill_space_dep(&mut self) {
        self.mark_frame_deps(|deps| deps.fill_space = true);
    }

    pub(super) fn mark_stroke_space_dep(&mut self) {
        self.mark_frame_deps(|deps| deps.stroke_space = true);
    }

    pub(super) fn mark_text_state_dep(&mut self) {
        self.mark_frame_deps(|deps| deps.text = true);
    }

    pub(super) fn propagate_cached_deps(&mut self, deps: FrameDeps, text_delta: bool) {
        for active in &mut self.frame_deps {
            active.stream_ctm |= deps.stream_ctm;
            active.fill_space |= deps.fill_space;
            active.stroke_space |= deps.stroke_space;
            active.text |= deps.text || text_delta;
        }
    }

    pub(super) fn capture_seed(&self, stream_ctm: Matrix) -> FrameSeed {
        FrameSeed {
            stream_ctm,
            fill_space: self.fill_space.clone(),
            stroke_space: self.stroke_space.clone(),
            text: self.text.seed(),
        }
    }

    pub(super) fn lookup_form_frame(
        &mut self,
        owner: FrameOwner,
        context: FrameContext,
    ) -> Option<(u32, FrameDeps)> {
        let stream_ctm = self.ctm;
        let fill_space = &self.fill_space;
        let stroke_space = &self.stroke_space;
        let text = self.text.seed();
        let index = self.form_frame_cache.iter().rposition(|entry| {
            entry.matches(owner, context, stream_ctm, fill_space, stroke_space, text)
        })?;
        let entry = self.form_frame_cache.remove(index);
        let result = (entry.frame_id, entry.deps);
        self.form_frame_cache.push(entry);
        Some(result)
    }

    pub(super) fn lookup_type3_frame(
        &mut self,
        owner: FrameOwner,
        context: FrameContext,
    ) -> Option<(u32, FrameDeps)> {
        let stream_ctm = self.stream_ctm;
        let fill_space = &self.fill_space;
        let stroke_space = &self.stroke_space;
        let text = self.text.seed();
        let index = self.type3_frame_cache.iter().rposition(|entry| {
            entry.matches(owner, context, stream_ctm, fill_space, stroke_space, text)
        })?;
        let entry = self.type3_frame_cache.remove(index);
        let result = (entry.frame_id, entry.deps);
        self.type3_frame_cache.push(entry);
        Some(result)
    }

    pub(super) fn record_form_frame_cache(&mut self, entry: CachedPdfFrame) {
        if self.form_frame_cache.len() >= FORM_FRAME_CACHE_CAPACITY {
            self.form_frame_cache.drain(..1);
        }
        self.form_frame_cache.push(entry);
    }

    pub(super) fn record_type3_frame_cache(&mut self, entry: CachedPdfFrame) {
        if self.type3_frame_cache.len() >= TYPE3_FRAME_CACHE_CAPACITY {
            self.type3_frame_cache.drain(..1);
        }
        self.type3_frame_cache.push(entry);
    }

    pub(super) fn restore_barrier_gstate(&mut self) {
        if let Some(entry) = self.space_stack.pop() {
            if entry.barrier {
                self.restore_gstate(entry);
            }
        }
    }
}
