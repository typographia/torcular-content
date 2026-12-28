//! L1/L2 — the page tree, resources, fonts and content interpreter.
//!
//! The interpreter is the only place that computes text placement.  It emits
//! both a [`torcular_layout::LayoutPage`] (text geometry for translation) and,
//! later, a display list for the renderer.

#[cfg(target_os = "macos")]
compile_error!(
    "Torcular does not support native macOS builds; supported targets are Linux, Windows, and wasm32-unknown-unknown"
);

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use rustc_hash::FxHashMap;

pub mod a11y;
pub mod audit;
pub mod dss;
pub mod actions;
pub mod annotations;
pub mod appearance;
pub mod attachments;
mod bundled;
pub mod cmap;
pub mod font;
pub mod forms;
mod forms_support;
mod glyphnames_agl;
pub mod icons;
pub mod images;
#[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
pub use torcular_harfbuzz as harfbuzz;
pub mod interp;
pub use interp::page_rules;
pub mod labels;
pub mod transitions;
pub mod links;
pub mod manifest;
pub mod metadata;
pub mod outline;
pub mod page;
pub mod ps_egraph;
pub mod ps_ir;
#[cfg(feature = "ps-jit")]
pub mod ps_jit;
pub mod ps_vm;
pub mod regions;
mod rich_break;
pub mod rich_text;
pub mod spans;
pub mod standard_font_cid;
pub mod structure;
pub mod substitute;
mod symbol_encoding;
pub mod textpage;
/// The XFA packet model, re-exported so hosts that already depend on
/// content can read packets/datasets without a second dependency edge.
pub use torcular_xfa;

pub mod xfa_codabar;
pub mod xfa_code11;
pub mod xfa_code2of5;
pub mod xfa_code128;
pub mod xfa_code39;
pub mod xfa_code49;
mod xfa_code49_tables;
pub mod xfa_code93;
pub mod xfa_datamatrix;
pub mod xfa_ean;
pub mod xfa_image_decode;
pub mod xfa_itf;
pub mod xfa_marks;
pub mod xfa_page;
pub mod xfa_pdf417;

pub use actions::{document_actions, DocumentActions, PageActions};
pub use annotations::{document_annotations, Annotation};
pub use attachments::{document_attachments, Attachment};
pub use font::{clear_legacy_font_cache, Font, TextPiece};
mod errors;
pub mod ocsp;
pub mod pubsec;
pub mod signature;

pub use forms::{
    build_submit_request, byte_range_covers_document, document_form_fields, document_signatures,
    FieldActions, FieldType, FormField, SignatureField, SubmitRequest,
};
pub use dss::{document_dss, DssData};
pub use icons::{document_icons, DocumentIcon};
pub use images::{page_images, ExtractedImage, ImageDecodeError, ImageError};
pub use interp::{
    fonts_for_resources, page_fonts, page_fonts_with_search, AnnotationVisibility, FontCache,
    ImageCache, InterpretError, Interpreter,
};
pub use labels::{document_page_labels, PageLabel};
pub use transitions::{document_page_transitions, PageTransition};
pub use links::{document_links, Link, LinkTarget};
pub use manifest::{document_manifest, Manifest, ManifestPage};
pub use metadata::{document_metadata, parse_xmp, xmp_packet, DocumentMetadata, XmpMetadata};
pub use ocsp::{OcspCertStatus, OcspResponse};
pub use outline::{document_outlines, OutlineItem};
pub use page::{document_info, DocumentInfo, PageInfo, PageTreeError};
pub use pubsec::{unlock_pubsec, unlock_pubsec_with_recipient, EnvelopedContent, PubSecRecipient};
pub use regions::{
    line_for_box, page_regions, LayoutRegion, PageRegions, RegionKind, RegionOverlap,
    RegionTextLine,
};
pub use signature::{
    archive_timestamp_chain, signer_fingerprint, ArchiveTimestamp, ArchiveTimestampChain,
    ChainTrust, FingerprintTrust, NoTrust, SignatureTrustProvider, SignatureVerification,
    TrustDecision,
};
pub use spans::{scan_marked_content_spans, scan_text_spans, MarkedContentSpan, TextSpans};
pub use substitute::{FontRequest, FontSearch, HostFont, SubstituteFont};
pub use xfa_page::{
    layout_xfa_page, layout_xfa_page_items, layout_xfa_page_with_datasets, layout_xfa_pages,
    page_is_xfa_fallback, paint_xfa_page, paint_xfa_page_with_datasets,
    paint_xfa_page_with_options, xfa_substitute_face, XfaPageRender, XfaPaintOutcome,
};

/// Optional host hook for evaluating `/FunctionType 4` PostScript grids in
/// one batch.  `input_data` is row-major `count * inputs` f32 values; the
/// result must be `count * outputs` values, or `None` to fall back to the
/// interpreter.  The web adapter registers a wasm-JIT implementation; native
/// and default builds leave the hook unset.
pub type Type4BatchExecutor =
    fn(source: &str, inputs: usize, outputs: usize, input_data: &[f32]) -> Option<Vec<f32>>;

static TYPE4_BATCH_EXECUTOR: Mutex<Option<Type4BatchExecutor>> = Mutex::new(None);

/// Selects the PostScript execution engine for `/FunctionType 4` fallback
/// evaluation.  The explicit VM is the default.  The legacy tree interpreter
/// exists only when the `interp` feature is enabled (deprecated opt-in
/// comparison path); without that feature the old evaluator is fully stripped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PostScriptMode {
    /// Legacy tree-walking interpreter.  Present only with feature `interp`.
    #[cfg(feature = "interp")]
    #[deprecated(
        note = "use PostScriptMode::Vm; the legacy interpreter is kept only for comparison"
    )]
    Interp = 0,
    /// Explicit Ghostscript/PostScript-style VM.
    #[default]
    Vm = 1,
}

#[cfg(feature = "interp")]
static POSTSCRIPT_MODE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(PostScriptMode::Vm as u8);

/// Selects the PostScript execution engine.  `Vm` is the default; `Interp`
/// is deprecated and only available with feature `interp`.
pub fn set_postscript_mode(mode: PostScriptMode) {
    #[cfg(feature = "interp")]
    POSTSCRIPT_MODE.store(mode as u8, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "interp"))]
    let _ = mode;
}

pub fn postscript_mode() -> PostScriptMode {
    #[cfg(feature = "interp")]
    {
        match POSTSCRIPT_MODE.load(std::sync::atomic::Ordering::Relaxed) {
            1 => PostScriptMode::Vm,
            #[allow(deprecated)]
            _ => PostScriptMode::Interp,
        }
    }
    #[cfg(not(feature = "interp"))]
    {
        PostScriptMode::Vm
    }
}

/// Register (or clear with `None`) the process-wide Type 4 batch executor.
/// The executor must validate its own input; the renderer only trusts a
/// result whose length matches the requested sample count.
pub fn set_type4_batch_executor(executor: Option<Type4BatchExecutor>) {
    if let Ok(mut slot) = TYPE4_BATCH_EXECUTOR.lock() {
        *slot = executor;
    }
}

pub(crate) fn type4_batch_executor() -> Option<Type4BatchExecutor> {
    TYPE4_BATCH_EXECUTOR.lock().ok().and_then(|slot| *slot)
}

thread_local! {
    /// Wall-clock deadline for display-list construction (content evaluation).
    /// Set by hosts that render with a per-request budget, so expensive
    /// `/FunctionType 4` shading sampling cannot outlive the render deadline.
    static CONTENT_DEADLINE: Cell<Option<web_time::Instant>> = const { Cell::new(None) };
    /// Remaining PostScript VM instructions a shading may spend.  `None` when
    /// no shading sampling scope is active; `Some(0)` means the budget is gone.
    static TYPE4_REMAINING_STEPS: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Runs `f` with a wall-clock deadline visible to content evaluation.
/// Shading sampling that passes the deadline is skipped instead of running
/// unbounded; nested scopes restore the previous deadline.
pub fn with_content_deadline<T>(deadline: Option<web_time::Instant>, f: impl FnOnce() -> T) -> T {
    CONTENT_DEADLINE.with(|slot| {
        let previous = slot.replace(deadline);
        let result = f();
        slot.set(previous);
        result
    })
}

pub(crate) fn content_deadline_expired() -> bool {
    CONTENT_DEADLINE.with(|slot| {
        slot.get()
            .is_some_and(|deadline| web_time::Instant::now() >= deadline)
    })
}

/// Scope guard that gives one shading parse a bounded PostScript instruction
/// budget and restores the previous budget on drop.
pub(crate) struct Type4StepBudget {
    previous: Option<u64>,
}

impl Type4StepBudget {
    pub(crate) fn enter(budget: u64) -> Self {
        let previous = TYPE4_REMAINING_STEPS.with(|slot| {
            let previous = slot.get();
            let effective = previous.map_or(budget, |remaining| remaining.min(budget));
            slot.set(Some(effective));
            previous
        });
        Self { previous }
    }
}

impl Drop for Type4StepBudget {
    fn drop(&mut self) {
        TYPE4_REMAINING_STEPS.with(|slot| slot.set(self.previous));
    }
}

/// True when a shading parse must stop: the host deadline passed or the
/// cumulative PostScript instruction budget is exhausted.
pub(crate) fn type4_budget_exhausted() -> bool {
    content_deadline_expired()
        || TYPE4_REMAINING_STEPS.with(|slot| slot.get().is_some_and(|remaining| remaining == 0))
}

/// Records PostScript instructions executed by a shading Type 4 evaluation.
pub(crate) fn consume_type4_steps(steps: u64) {
    TYPE4_REMAINING_STEPS.with(|slot| {
        if let Some(remaining) = slot.get() {
            slot.set(Some(remaining.saturating_sub(steps)));
        }
    });
}

use torcular_layout::{
    FontId, GlyphCompact, GlyphPaint, GlyphStyle, GlyphText, LayoutPage, Point, Rect,
    TextDirection, NO_MCID,
};

/// Text rendered below this effective size (after the text matrix and CTM)
/// is invisible in practice and is not part of pdfium's text page.
const MIN_TEXT_SIZE: f64 = 0.02;

/// True for the scripts that are written right-to-left.
pub(crate) fn is_rtl_char(ch: char) -> bool {
    let code = ch as u32;
    matches!(
        code,
        0x0590..=0x05FF
            | 0x0600..=0x06FF
            | 0x0700..=0x074F
            | 0x0750..=0x077F
            | 0x0780..=0x07BF
            | 0x07C0..=0x07FF
            | 0x0800..=0x08FF
            | 0xFB1D..=0xFB4F
            | 0xFB50..=0xFDFF
            | 0xFE70..=0xFEFF
            | 0x10800..=0x10FFF
            | 0x1E800..=0x1EFFF
    )
}

/// Zero-width format characters that do not contribute to the text layer.
fn is_ignorable_text(text: &str) -> bool {
    text.is_empty()
        || text.chars().all(|ch| {
            matches!(
                ch,
                '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
            )
        })
}

/// Convert a value to millionths, rounding half away from zero.
///
/// This is `(value * 1_000_000.0).round() as i64` without a libm `round`
/// call on the common path: truncate toward zero, then move one step when
/// the fraction reaches a half.  Non-finite and out-of-range values take the
/// standard implementation.
#[inline]
pub(crate) fn round_to_i64(value: f64) -> i64 {
    // The hardware conversion saturates at i64::MAX/MIN for non-finite or
    // out-of-range values, which is also what `f64::round() as i64` does.
    // The saturating adjustment keeps NaN (fraction comparisons false) and
    // infinities (cast already at an extreme) on the same path.
    let truncated = value as i64;
    let fraction = value - truncated as f64;
    if fraction >= 0.5 {
        truncated.saturating_add(1)
    } else if fraction <= -0.5 {
        truncated.saturating_sub(1)
    } else {
        truncated
    }
}

/// Magnitude of a matrix column.  IEEE `hypot(a, 0)` is exactly `|a|`, so
/// unrotated text skips the libm call.
#[inline]
pub(crate) fn column_length(a: f64, b: f64) -> f64 {
    if b == 0.0 {
        a.abs()
    } else {
        a.hypot(b)
    }
}

#[inline]
pub(crate) fn to_micro(value: f64) -> i64 {
    round_to_i64(value * 1_000_000.0)
}

/// A 2D affine matrix in PDF's `[a b c d e f]` convention.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matrix {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Matrix {
    pub const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    pub const fn new(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Self {
        Self { a, b, c, d, e, f }
    }

    pub const fn translate(x: f64, y: f64) -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, x, y)
    }

    pub fn apply(self, point: Point) -> (f64, f64) {
        self.apply_xy(point.x as f64, point.y as f64)
    }

    pub fn apply_xy(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// Matrix product, with PDF's row-vector convention: `self` is applied
    /// first, then `rhs`.
    pub fn inverse(self) -> Option<Self> {
        let determinant = self.a * self.d - self.b * self.c;
        if determinant.abs() <= f64::EPSILON {
            return None;
        }
        let inverse = 1.0 / determinant;
        Some(Self {
            a: self.d * inverse,
            b: -self.b * inverse,
            c: -self.c * inverse,
            d: self.a * inverse,
            e: (self.c * self.f - self.d * self.e) * inverse,
            f: (self.b * self.e - self.a * self.f) * inverse,
        })
    }

    pub fn then(self, rhs: Self) -> Self {
        Self {
            a: self.a * rhs.a + self.b * rhs.c,
            b: self.a * rhs.b + self.b * rhs.d,
            c: self.c * rhs.a + self.d * rhs.c,
            d: self.c * rhs.b + self.d * rhs.d,
            e: self.e * rhs.a + self.f * rhs.c + rhs.e,
            f: self.e * rhs.b + self.f * rhs.d + rhs.f,
        }
    }

    pub fn to_micro(self) -> [i64; 6] {
        let q = to_micro;
        [
            q(self.a),
            q(self.b),
            q(self.c),
            q(self.d),
            q(self.e),
            q(self.f),
        ]
    }
}

pub(crate) fn clamp_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// The text state parameters of ISO 32000-1 §9.3.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextState {
    pub font_size: f64,
    pub char_spacing: f64,
    pub word_spacing: f64,
    /// `/Tz` divided by 100.
    pub h_scale: f64,
    pub leading: f64,
    pub rise: f64,
    pub render_mode: u8,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            font_size: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            h_scale: 1.0,
            leading: 0.0,
            rise: 0.0,
            render_mode: 0,
        }
    }
}

impl TextState {
    /// The horizontal displacement of one glyph, in text space.
    ///
    /// `w_glyph` is in glyph space; `font_matrix_a` is usually 0.001.
    /// `tj` is the TJ number (0 for the `Tj` operator).  `word_spacing`
    /// applies only to single-byte code 32 in horizontal writing mode.
    pub fn advance_x(&self, w_glyph: f64, font_matrix_a: f64, tj: f64, word_space: bool) -> f64 {
        let w_text = w_glyph * font_matrix_a;
        let word_spacing = if word_space { self.word_spacing } else { 0.0 };
        (w_text * self.font_size + self.char_spacing + word_spacing - tj / 1000.0 * self.font_size)
            * self.h_scale
    }

    /// The vertical displacement used by writing mode 1 (`W2` metrics).
    /// `w_vertical` is normally negative, so the text advances down the page.
    pub fn advance_y(&self, w_vertical: f64, font_matrix_a: f64, tj: f64, word_space: bool) -> f64 {
        let w_text = w_vertical * font_matrix_a;
        let word_spacing = if word_space { self.word_spacing } else { 0.0 };
        w_text * self.font_size + self.char_spacing + word_spacing - tj / 1000.0 * self.font_size
    }

    /// `Tsm = [Tfs*Th, 0, 0, Tfs, 0, Ts]`.
    pub fn text_space_matrix(&self) -> Matrix {
        Matrix::new(
            self.font_size * self.h_scale,
            0.0,
            0.0,
            self.font_size,
            0.0,
            self.rise,
        )
    }

    /// `Trm = Tsm × Tm × CTM`.
    pub fn rendering_matrix(&self, tm: Matrix, ctm: Matrix) -> Matrix {
        self.text_space_matrix().then(tm).then(ctm)
    }
}

/// Decoded text for one character code without forcing every code through an
/// allocation.  Most codes map to one `char`; ligatures and multi-codepoint
/// ToUnicode entries keep an owned string; simple-font tables share theirs.
#[derive(Clone, Debug)]
pub enum DecodedText {
    Char(char),
    Shared(Arc<str>),
    Owned(String),
    /// A known base encoding has no entry for this code: there is no
    /// character, but the glyph still advances and occludes ink.  The layout
    /// keeps it as an advance-only glyph so a translation's slot width does
    /// not shrink (GlyphFlags::unicode_map_error).
    Unmapped,
}

impl DecodedText {
    /// True when the text is a non-empty run of white-space: a word boundary
    /// even if the layout gate drops the glyph.
    pub fn is_whitespace(&self) -> bool {
        match self {
            Self::Char(ch) => ch.is_whitespace(),
            Self::Shared(text) => !text.is_empty() && text.chars().all(char::is_whitespace),
            Self::Owned(text) => !text.is_empty() && text.chars().all(char::is_whitespace),
            Self::Unmapped => false,
        }
    }

    /// True when the text carries no visible character: empty, or only
    /// zero-width format marks.
    pub fn is_ignorable(&self) -> bool {
        fn ignorable(ch: char) -> bool {
            matches!(
                ch,
                '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
            )
        }
        match self {
            Self::Char(ch) => ignorable(*ch),
            Self::Shared(text) => text.is_empty() || text.chars().all(ignorable),
            Self::Owned(text) => text.is_empty() || text.chars().all(ignorable),
            // Unmapped is not "ignorable": the glyph keeps its advance.
            Self::Unmapped => false,
        }
    }

    /// Decode ToUnicode units, keeping the common single-BMP-unit case as a
    /// `char`.
    pub fn from_utf16(units: &[u16]) -> Self {
        if let [unit] = units {
            if let Some(ch) = char::from_u32(u32::from(*unit)) {
                return Self::Char(ch);
            }
        }
        Self::Owned(String::from_utf16_lossy(units))
    }
}

impl From<char> for DecodedText {
    fn from(ch: char) -> Self {
        Self::Char(ch)
    }
}

impl From<&str> for DecodedText {
    fn from(text: &str) -> Self {
        Self::Owned(text.to_string())
    }
}

impl From<String> for DecodedText {
    fn from(text: String) -> Self {
        Self::Owned(text)
    }
}

impl From<Arc<str>> for DecodedText {
    fn from(text: Arc<str>) -> Self {
        Self::Shared(text)
    }
}

/// The resolved inputs for one glyph.  Grouped so the interpreter API does not
/// grow an argument list per PDF text parameter.
#[derive(Clone, Debug)]
pub struct GlyphInput {
    pub text: DecodedText,
    /// Source character code before ToUnicode; the text page uses it to
    /// identify redraws of the same glyph (pdfium's CharInfo char_code).
    pub char_code: u32,
    pub gid: u32,
    /// Marked-content id of the enclosing marked-content span.
    pub mcid: Option<u32>,
    pub font: Option<std::sync::Arc<str>>,
    /// Pre-interned font id; `u32::MAX` asks `record_glyph` to intern.
    pub font_id: FontId,
    pub w_glyph: f64,
    pub font_matrix_a: f64,
    pub tj: f64,
    pub bbox_tight: Rect,
    pub bbox_loose: Rect,
    /// Vertical-glyph origin offset in text space em units.  `/W2` stores
    /// `v1x` and `v1y` in 1/1000 em; the caller converts them to this form.
    pub origin_offset: (f64, f64),
    /// True only for the single-byte code 32 in horizontal writing mode; the
    /// word-spacing parameter `Tw` applies to that code alone.
    pub word_space: bool,
    /// Vertical writing mode.  `w_vertical` is the `W2` value; when it is
    /// absent the caller falls back to zero and the glyph does not advance.
    pub vertical: bool,
    pub w_vertical: f64,
    /// The fill colour at the show operation, as sRGB bytes — captured for
    /// the translation write path so re-emitted text keeps the source
    /// colour.  Alpha is not carried (invisible text is gated by the
    /// render mode elsewhere).
    pub fill_rgb: [u8; 3],
    /// Text rise (Ts) in unscaled text space, threaded for the pdf.js
    /// textRise-corrected line-jump delta (evaluator.js:2927-2934).
    pub rise: f64,
    /// The face's /FontDescriptor /ItalicAngle in millidegrees (0 =
    /// upright/unknown) — the translation writer's synthetic-oblique
    /// shear is tan(angle).
    pub italic_angle_mdeg: i32,
    /// Pre-interned style id; `u32::MAX` asks the recorder to build one.
    pub style_id: u32,
}

/// Per-show-string values that do not change while a text matrix advances by
/// pure translation: the effective font size, raw Tfs, and the first four
/// (linear) components of the rendering matrix.
#[derive(Clone, Copy)]
pub(crate) struct GlyphMetrics {
    effective_size: f64,
    font_size_micro: i64,
    tfs_micro: i64,
    trm_abcd_micro: [i64; 4],
}

/// The first slice of the content interpreter: text state, text matrix and the
/// glyphs emitted so far.  Graphics operators land in M2.
#[derive(Clone, Debug)]
pub struct ContentInterpreter {
    pub text_state: TextState,
    pub text_matrix: Matrix,
    pub ctm: Matrix,
    pub text_object: u32,
    pub show_object: u32,
    pub page: LayoutPage,
    /// Store loose boxes/render modes in the parallel paint vector.
    pub paint_glyphs: bool,
    /// Interned font names for this page.
    font_ids: FxHashMap<Arc<str>, FontId>,
    font_ptr_ids: FxHashMap<usize, FontId>,
    /// Nesting depth of a Type3 CharProc execution.  Text drawn inside a
    /// CharProc paints, but is not a page text object: pdfium's text page
    /// sees only the Type3 character that showed it (CPDF_Type3Char renders
    /// the form outside the page object list).
    pub(crate) type3_char_depth: usize,
    /// A whitespace glyph was dropped since the last visible glyph (size gate
    /// or an empty show).  pdf.js keeps the same page-global "last two
    /// characters" state (saveLastChar) so two words stay separated even when
    /// the glyph itself never reaches the text layer.
    pending_space: bool,
}

impl ContentInterpreter {
    pub fn new(page: LayoutPage) -> Self {
        Self {
            text_state: TextState::default(),
            text_matrix: Matrix::IDENTITY,
            ctm: Matrix::IDENTITY,
            text_object: 0,
            show_object: 0,
            page,
            paint_glyphs: true,
            font_ids: FxHashMap::default(),
            font_ptr_ids: FxHashMap::default(),
            type3_char_depth: 0,
            pending_space: false,
        }
    }

    pub(crate) fn set_paint_glyphs(&mut self, enabled: bool) {
        self.paint_glyphs = enabled;
    }

    pub(crate) fn font_id_for(&mut self, font: &Arc<str>) -> FontId {
        let pointer = Arc::as_ptr(font) as *const u8 as usize;
        if let Some(&id) = self.font_ptr_ids.get(&pointer) {
            return id;
        }
        let id = self.intern_font_for_glyphs(font);
        self.font_ptr_ids.insert(pointer, id);
        id
    }

    pub(crate) fn intern_font_for_glyphs(&mut self, font: &Arc<str>) -> FontId {
        if let Some(&id) = self.font_ids.get(font) {
            return id;
        }
        let id = self.page.fonts.len() as FontId;
        self.page.fonts.push(Arc::clone(font));
        self.font_ids.insert(Arc::clone(font), id);
        id
    }

    /// Records a glyph whose width has already been resolved from the font
    /// dictionary.  The caller supplies the tight and loose boxes; a later
    /// slice derives them from the font program.
    pub fn record_glyph(&mut self, input: GlyphInput) {
        let trm = self.text_state.rendering_matrix(self.text_matrix, self.ctm);
        // The text-matrix translation is in user-space points; the text
        // rendering matrix includes the font-size scale and must not be
        // applied to the already-scaled advance.
        let text_to_user = self.text_matrix.then(self.ctm);
        let metrics = self.prepare_glyph_metrics(trm);
        let _ = self.record_glyph_prepared(input, trm, text_to_user, metrics);
    }

    /// Values shared by every glyph of one show operation.  `None` for a
    /// non-finite linear part, where pure translation can change it.
    pub(crate) fn prepare_glyph_metrics(&self, trm: Matrix) -> Option<GlyphMetrics> {
        if !(trm.a.is_finite() && trm.b.is_finite() && trm.c.is_finite() && trm.d.is_finite()) {
            return None;
        }
        let effective_size = column_length(trm.a, trm.b).min(column_length(trm.c, trm.d));
        Some(GlyphMetrics {
            effective_size,
            font_size_micro: to_micro(effective_size),
            tfs_micro: to_micro(self.text_state.font_size),
            trm_abcd_micro: [
                to_micro(trm.a),
                to_micro(trm.b),
                to_micro(trm.c),
                to_micro(trm.d),
            ],
        })
    }

    /// [`ContentInterpreter::record_glyph`] with the rendering and
    /// text-to-user matrices already computed by the caller.
    #[inline]
    pub(crate) fn record_glyph_prepared(
        &mut self,
        input: GlyphInput,
        trm: Matrix,
        text_to_user: Matrix,
        metrics: Option<GlyphMetrics>,
    ) -> (f64, f64) {
        let (dx, dy) = if input.vertical {
            (
                0.0,
                self.text_state.advance_y(
                    input.w_vertical,
                    input.font_matrix_a,
                    input.tj,
                    input.word_space,
                ),
            )
        } else {
            (
                self.text_state.advance_x(
                    input.w_glyph,
                    input.font_matrix_a,
                    input.tj,
                    input.word_space,
                ),
                0.0,
            )
        };
        let (origin_x, origin_y) = if input.origin_offset == (0.0, 0.0) {
            (trm.e, trm.f)
        } else {
            trm.apply_xy(input.origin_offset.0, input.origin_offset.1)
        };
        // The vertical-metrics shift moves the glyph origin away from the
        // text-object position.  Keep it per glyph (pdfium's `Item::origin_`
        // carries the same offset) so text-page word gaps can compare object
        // positions rather than glyph positions.
        let shift = if input.origin_offset == (0.0, 0.0) {
            Point::ZERO
        } else {
            Point::new(to_micro(origin_x - trm.e), to_micro(origin_y - trm.f))
        };
        let base_x = text_to_user.e;
        let base_y = text_to_user.f;
        let (next_x, next_y) = if input.vertical {
            (
                text_to_user.c * dy + text_to_user.e,
                text_to_user.d * dy + text_to_user.f,
            )
        } else {
            (
                text_to_user.a * dx + text_to_user.e,
                text_to_user.b * dx + text_to_user.f,
            )
        };
        // pdf.js's comparison anchor (prevTransform) is the pen after the
        // glyph-width translate but BEFORE the charSpacing / wordSpacing /
        // TJ application (evaluator.js:3098-3111) — the pure width.  The
        // line walk must compare against this pen, not the full advance,
        // or run gaps miss the space-in-flow window by the trailing Tc.
        let (pen_x, pen_y) = if input.vertical {
            let py = input.w_vertical * input.font_matrix_a * self.text_state.font_size;
            (
                text_to_user.c * py + text_to_user.e,
                text_to_user.d * py + text_to_user.f,
            )
        } else {
            let px = input.w_glyph
                * input.font_matrix_a
                * self.text_state.font_size
                * self.text_state.h_scale;
            (
                text_to_user.a * px + text_to_user.e,
                text_to_user.b * px + text_to_user.f,
            )
        };
        let pen = Point::new(to_micro(pen_x - base_x), to_micro(pen_y - base_y));
        // pdfium's text page omits sub-visible text and zero-width format
        // characters.  The advance still has to be applied so the following
        // visible glyphs stay in place.
        let effective_size = metrics.map_or_else(
            || column_length(trm.a, trm.b).min(column_length(trm.c, trm.d)),
            |metrics| metrics.effective_size,
        );
        let unmapped = matches!(input.text, DecodedText::Unmapped);
        let visible = effective_size >= MIN_TEXT_SIZE
            && (unmapped || !input.text.is_ignorable())
            && self.type3_char_depth == 0;
        if !visible && !unmapped && input.text.is_whitespace() {
            // The glyph is not recorded (e.g. a degenerate [0 0 0 1 0 0]
            // matrix), but it still separates two words.
            self.pending_space = true;
        }
        if visible {
            let advance = Point::new(to_micro(next_x - base_x), to_micro(next_y - base_y));
            let origin = Point::new(to_micro(origin_x), to_micro(origin_y));
            // A single glyph can map to several Unicode characters (a
            // ligature, or a multi-character ToUnicode destination).  pdfium
            // emits one text-page character per code point at the same origin;
            // keep the whole advance on the last one so the text matrix still
            // moves by the ligature width.
            let (trm_e, trm_f) = if self.paint_glyphs {
                (to_micro(trm.e), to_micro(trm.f))
            } else {
                (0, 0)
            };
            let style_id = if input.style_id != u32::MAX {
                input.style_id
            } else {
                let font_id = if input.font_id == u32::MAX {
                    let empty = Arc::<str>::from("");
                    self.intern_font_for_glyphs(input.font.as_ref().unwrap_or(&empty))
                } else {
                    input.font_id
                };
                let rise_device = if input.rise == 0.0 {
                    0
                } else {
                    to_micro(text_to_user.apply_xy(0.0, input.rise).1 - base_y)
                };
                let font_size_micro = metrics.map_or_else(
                    || to_micro(effective_size),
                    |metrics| metrics.font_size_micro,
                );
                let tfs_micro = metrics.map_or_else(
                    || to_micro(self.text_state.font_size),
                    |metrics| metrics.tfs_micro,
                );
                let trm_abcd = metrics.map_or_else(
                    || {
                        let micro = trm.to_micro();
                        [micro[0], micro[1], micro[2], micro[3]]
                    },
                    |metrics| metrics.trm_abcd_micro,
                );
                let mcid = input.mcid.map_or(NO_MCID, |id| id.saturating_add(1));
                self.page.intern_style(GlyphStyle {
                    trm: trm_abcd,
                    font_size: font_size_micro,
                    font: font_id,
                    text_object: self.text_object,
                    show_object: self.show_object,
                    mcid,
                    marked: 0,
                    tfs: clamp_i32(tfs_micro),
                    rise: clamp_i32(rise_device),
                    italic_angle_mdeg: input.italic_angle_mdeg,
                    vertical: input.vertical,
                    fill_rgb: input.fill_rgb,
                    band_top: 0,
                    band_bottom: 0,
                    ink: [0; 4],
                    metric_bits: GlyphStyle::compute_metrics(trm_abcd, input.vertical),
                })
            };
            let origin_compact = self.page.compact_origin(origin);
            let mut pending_space = std::mem::take(&mut self.pending_space);
            let mut glyph_flags = torcular_layout::GlyphFlags::default();
            glyph_flags.set_unicode_map_error(unmapped);
            macro_rules! push_glyph {
                ($ch:expr, $text:expr, $last:expr) => {
                    let advance = if $last { advance } else { Point::ZERO };
                    let pen_value = if $last { pen } else { Point::ZERO };
                    let advance_id = self.page.compact_advance(advance);
                    let pen_delta = self.page.compact_pen(pen_value, advance);
                    let text_flags = torcular_layout::text_flags_for_char($ch);
                    let mut flags = glyph_flags;
                    if pending_space {
                        flags.set_synthetic_space_before(true);
                        pending_space = false;
                    }
                    self.page.glyphs.push(GlyphCompact {
                        text: $text,
                        char_code: input.char_code,
                        origin: origin_compact,
                        advance: advance_id,
                        pen_delta,
                        shift: [shift.x, shift.y],
                        style: style_id,
                        dir: if is_rtl_char($ch) {
                            TextDirection::Rtl
                        } else {
                            TextDirection::Ltr
                        },
                        flags,
                        text_flags,
                    });
                    self.page.bboxes.push(input.bbox_tight);
                    if self.paint_glyphs {
                        self.page.paint.push(GlyphPaint {
                            bbox_loose: input.bbox_loose,
                            render_mode: self.text_state.render_mode,
                            gid: input.gid,
                            trm_e,
                            trm_f,
                        });
                    }
                };
            }
            match input.text {
                DecodedText::Char(ch) => {
                    push_glyph!(ch, GlyphText::char(ch), true);
                }
                DecodedText::Shared(text) => {
                    let mut characters = text.chars().peekable();
                    while let Some(ch) = characters.next() {
                        let last = characters.peek().is_none();
                        push_glyph!(ch, GlyphText::char(ch), last);
                    }
                }
                DecodedText::Owned(text) => {
                    let mut characters = text.chars().peekable();
                    while let Some(ch) = characters.next() {
                        let last = characters.peek().is_none();
                        push_glyph!(ch, GlyphText::char(ch), last);
                    }
                }
                DecodedText::Unmapped => {
                    // Advance-only glyph: no character reaches the text layer,
                    // but the ink keeps its width for the translation budget.
                    let id = self.page.empty_text_id();
                    push_glyph!('\u{0}', GlyphText::id(id), true);
                }
            }
        }
        self.text_matrix = Matrix::translate(dx, dy).then(self.text_matrix);
        (dx, dy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_keeps_a_point() {
        let (x, y) = Matrix::IDENTITY.apply(Point::new(100, 200));
        assert!((x - 100.0).abs() < 1e-9);
        assert!((y - 200.0).abs() < 1e-9);
    }

    #[test]
    fn translation_is_applied_after_identity() {
        let m = Matrix::IDENTITY.then(Matrix::translate(5.0, 7.0));
        let (x, y) = m.apply(Point::new(1, 2));
        assert!((x - 6.0).abs() < 1e-9);
        assert!((y - 9.0).abs() < 1e-9);
    }

    #[test]
    fn advance_matches_the_spec_formula() {
        let state = TextState {
            font_size: 12.0,
            char_spacing: 1.0,
            word_spacing: 2.0,
            h_scale: 0.5,
            ..TextState::default()
        };
        // (0.6 * 12 + 1 + 2) * 0.5 = 5.1
        assert!((state.advance_x(600.0, 0.001, 0.0, true) - 5.1).abs() < 1e-9);
    }

    #[test]
    fn tj_adjustment_is_thousandths_of_an_em() {
        let state = TextState {
            font_size: 12.0,
            ..TextState::default()
        };
        // (0.6 * 12 - 100/1000 * 12) = 6.0
        assert!((state.advance_x(600.0, 0.001, 100.0, false) - 6.0).abs() < 1e-9);
    }

    #[test]
    fn text_space_matrix_includes_rise() {
        let state = TextState {
            font_size: 10.0,
            h_scale: 2.0,
            rise: 3.0,
            ..TextState::default()
        };
        let m = state.text_space_matrix();
        assert_eq!(m.a, 20.0);
        assert_eq!(m.d, 10.0);
        assert_eq!(m.f, 3.0);
    }

    #[test]
    fn recorded_glyph_size_includes_the_ctm_scale() {
        let mut interp = ContentInterpreter::new(LayoutPage::new(0, Default::default()));
        interp.text_state.font_size = 1.0;
        interp.ctm = Matrix::new(12.0, 0.0, 0.0, 12.0, 0.0, 0.0);
        interp.record_glyph(GlyphInput {
            text: "A".into(),
            char_code: 36,
            gid: 36,
            font: Some("F1".into()),
            font_id: u32::MAX,
            w_glyph: 600.0,
            font_matrix_a: 0.001,
            tj: 0.0,
            bbox_tight: Rect::ZERO,
            bbox_loose: Rect::ZERO,
            origin_offset: (0.0, 0.0),
            word_space: false,
            mcid: None,
            fill_rgb: [0, 0, 0],
            vertical: false,
            w_vertical: 0.0,
            rise: 0.0,
            style_id: u32::MAX,
            italic_angle_mdeg: 0,
        });
        assert_eq!(
            interp.page.styles[interp.page.glyphs[0].style as usize].font_size,
            12_000_000
        );
    }

    #[test]
    fn record_glyph_advances_the_text_matrix() {
        let mut interp = ContentInterpreter::new(LayoutPage::new(0, Default::default()));
        interp.text_state.font_size = 12.0;
        interp.record_glyph(GlyphInput {
            text: "A".into(),
            char_code: 36,
            gid: 36,
            font: Some("F1".into()),
            font_id: u32::MAX,
            w_glyph: 600.0,
            font_matrix_a: 0.001,
            tj: 0.0,
            bbox_tight: Rect::ZERO,
            bbox_loose: Rect::ZERO,
            origin_offset: (0.0, 0.0),
            word_space: false,
            mcid: None,
            fill_rgb: [0, 0, 0],
            vertical: false,
            w_vertical: 0.0,
            rise: 0.0,
            style_id: u32::MAX,
            italic_angle_mdeg: 0,
        });
        assert_eq!(interp.page.glyphs.len(), 1);
        assert!((interp.text_matrix.e - 7.2).abs() < 1e-9);
    }
}

#[cfg(test)]
mod micro_rounding_tests {
    use super::to_micro;

    #[test]
    fn to_micro_matches_standard_rounding() {
        let mut values = vec![
            0.0,
            0.5,
            -0.5,
            1.0 / 3.0,
            -1.0 / 3.0,
            2.5,
            -2.5,
            123_456.789_012_345,
            -123_456.789_012_345,
            4.503_599_627_370_495e15,
            -4.503_599_627_370_495e15,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            9.3e18,
            -9.3e18,
        ];
        // Deterministic pseudo-random mantissas across the useful range.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..4096 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let unit = (state >> 11) as f64 / (1u64 << 53) as f64;
            values.push((unit - 0.5) * 2.0e10);
        }
        for value in values {
            let expected = (value * 1_000_000.0).round() as i64;
            assert_eq!(to_micro(value), expected, "value = {value:?}");
        }
    }
}
